// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::common::{
    decode_extended_attribute_value, encode_extended_attribute_value, extended_attributes_sender,
};
use crate::execution_scope::ExecutionScope;
use crate::file::common::new_connection_validate_options;
use crate::file::{File, FileIo, FileOptions, RawFileIoConnection, SyncMode};
use crate::name::Name;
use crate::node::OpenNode;
use crate::object_request::{
    ConnectionCreator, ObjectRequest, Representation, run_synchronous_future_or_spawn,
};
use crate::protocols::ToFileOptions;
use crate::request_handler::{RequestHandler, RequestListener};
use crate::token_registry::{TokenInterface, TokenRegistry, TokenTarget, Tokenizable};
use crate::{ObjectRequestRef, ProtocolsExt};
use anyhow::Error;
#[cfg(fuchsia_api_level_at_least = "HEAD")]
use flex_client::fidl::RequestStream as _;
use flex_client::fidl::{DiscoverableProtocolMarker as _, ServerEnd};
use flex_fuchsia_io as fio;
use futures::Stream;
use pin_project::pin_project;
use std::convert::TryInto as _;
use std::future::Future;
use std::ops::{ControlFlow, Deref, DerefMut};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use storage_trace::{self as trace, TraceFutureExt};
use zx_status::Status;

#[cfg(target_os = "fuchsia")]
use {
    crate::file::common::get_backing_memory_validate_flags, crate::temp_clone::TempClonable,
    fuchsia_async::unblock, std::io::SeekFrom,
};

struct TakeableStream<S>(Option<S>);

impl<S: Stream + Unpin> Stream for TakeableStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match &mut self.0 {
            Some(stream) => Pin::new(stream).poll_next(cx),
            None => Poll::Ready(None),
        }
    }
}

/// Replacement connection factory returned by [`File::enable_verity`] when a file switches to a
/// new node upon enabling fs-verity.
#[cfg(fuchsia_api_level_at_least = "HEAD")]
pub struct ReplacementConnection(
    Box<dyn FnOnce(ExecutionScope, FileOptions, u64) -> Result<PreparedReplacement, Status> + Send>,
);

#[cfg(fuchsia_api_level_at_least = "HEAD")]
struct PreparedReplacement(Option<Box<dyn FnOnce(fio::FileRequestStream) + Send>>);

/// Initializes a file connection and returns a future which will process the connection.
async fn create_connection<
    T: 'static + File,
    U: Deref<Target = OpenNode<T>> + DerefMut + IoOpHandler + Unpin,
>(
    scope: ExecutionScope,
    file: U,
    options: FileOptions,
    object_request: ObjectRequestRef<'_>,
) -> Result<(), Status> {
    new_connection_validate_options(&options, file.readable(), file.writable(), file.executable())?;

    file.open_file(&options).await?;
    if object_request.truncate {
        file.truncate(0).await?;
    }

    let connection = FileConnection { scope: scope.clone(), file, options };
    if let Ok(requests) = object_request.take().into_request_stream(&connection).await {
        scope.spawn(RequestListener::new(
            TakeableStream(Some(requests)),
            FileRequestHandler::Active(Tokenizable::new(connection)),
        ));
    }
    Ok(())
}

/// Trait for dispatching read, write, and seek FIDL requests.
trait IoOpHandler: Send + Sync + Sized + 'static {
    /// Reads at most `count` bytes from the file starting at the connection's seek offset and
    /// advances the seek offset.
    fn read(&mut self, count: u64) -> impl Future<Output = Result<Vec<u8>, Status>> + Send;

    /// Reads `count` bytes from the file starting at `offset`.
    fn read_at(
        &self,
        offset: u64,
        count: u64,
    ) -> impl Future<Output = Result<Vec<u8>, Status>> + Send;

    /// Writes `data` to the file starting at the connect's seek offset and advances the seek
    /// offset. If the connection is in append mode then the seek offset is moved to the end of the
    /// file before writing. Returns the number of bytes written.
    fn write(&mut self, data: Vec<u8>) -> impl Future<Output = Result<u64, Status>> + Send;

    /// Writes `data` to the file starting at `offset`. Returns the number of bytes written.
    fn write_at(
        &self,
        offset: u64,
        data: Vec<u8>,
    ) -> impl Future<Output = Result<u64, Status>> + Send;

    /// Modifies the connection's seek offset. Returns the connections new seek offset.
    fn seek(
        &mut self,
        offset: i64,
        origin: fio::SeekOrigin,
    ) -> impl Future<Output = Result<u64, Status>> + Send;

    /// Notifies the `IoOpHandler` that the flags of the connection have changed.
    fn set_flags(&mut self, flags: fio::Flags) -> Result<(), Status>;

    /// Duplicates the stream backing this connection if this connection is backed by a stream.
    /// Returns `None` if the connection is not backed by a stream.
    #[cfg(target_os = "fuchsia")]
    fn duplicate_stream(&self) -> Result<Option<zx::Stream>, Status>;

    /// Returns the connection's current seek offset so a replacement connection can preserve it.
    #[cfg(fuchsia_api_level_at_least = "HEAD")]
    fn current_seek(&self) -> u64 {
        0
    }

    /// Clones the connection
    fn clone_connection(&self, options: FileOptions) -> Result<Self, Status>;
}

/// Wrapper around a file that manages the seek offset of the connection and transforms `IoOpHandler`
/// requests into `FileIo` requests. All `File` requests are forwarded to `file`.
pub struct FidlIoConnection<T: 'static + File> {
    /// File that requests will be forwarded to.
    file: OpenNode<T>,

    /// Seek position. Next byte to be read or written within the buffer. This might be beyond the
    /// current size of buffer, matching POSIX:
    ///
    ///     http://pubs.opengroup.org/onlinepubs/9699919799/functions/lseek.html
    ///
    /// It will cause the buffer to be extended with zeroes (if necessary) when write() is called.
    // While the content in the buffer vector uses usize for the size, it is easier to use u64 to
    // match the FIDL bindings API. Pseudo files are not expected to cross the 2^64 bytes size
    // limit. And all the code is much simpler when we just assume that usize is the same as u64.
    // Should we need to port to a 128 bit platform, there are static assertions in the code that
    // would fail.
    seek: u64,

    /// Whether the connection is in append mode or not.
    is_append: bool,
}

impl<T: 'static + File> Deref for FidlIoConnection<T> {
    type Target = OpenNode<T>;

    fn deref(&self) -> &Self::Target {
        &self.file
    }
}

impl<T: 'static + File> DerefMut for FidlIoConnection<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.file
    }
}

impl<T: 'static + File + FileIo> FidlIoConnection<T> {
    /// Creates a new connection to serve the file that uses FIDL for all IO. The file will be
    /// served from a new async `Task`, not from the current `Task`. Errors in constructing the
    /// connection are not guaranteed to be returned, they may be sent directly to the client end of
    /// the connection. This method should be called from within an `ObjectRequest` handler to
    /// ensure that errors are sent to the client end of the connection.
    pub async fn create(
        scope: ExecutionScope,
        file: Arc<T>,
        options: impl ToFileOptions,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), Status> {
        let file = OpenNode::new(file);
        let options = options.to_file_options()?;
        create_connection(
            scope,
            FidlIoConnection { file, seek: 0, is_append: options.is_append },
            options,
            object_request,
        )
        .await
    }

    /// Similar to `create` but optimized for files whose implementation is synchronous and
    /// creating the connection is being done from a non-async context.
    pub fn create_sync(
        scope: ExecutionScope,
        file: Arc<T>,
        options: impl ToFileOptions,
        object_request: ObjectRequest,
    ) {
        run_synchronous_future_or_spawn(
            scope.clone(),
            object_request.handle_async(async |object_request| {
                Self::create(scope, file, options, object_request).await
            }),
        )
    }
}

impl<T: 'static + File + FileIo> ConnectionCreator<T> for FidlIoConnection<T> {
    fn create<'a>(
        scope: ExecutionScope,
        node: Arc<T>,
        protocols: impl ProtocolsExt,
        object_request: ObjectRequestRef<'a>,
    ) -> impl Future<Output = Result<(), Status>> + 'a {
        Self::create(scope, node, protocols, object_request)
    }
}

impl<T: 'static + File + FileIo> IoOpHandler for FidlIoConnection<T> {
    async fn read(&mut self, count: u64) -> Result<Vec<u8>, Status> {
        let buffer = self.read_at(self.seek, count).await?;
        let count: u64 = buffer.len().try_into().unwrap();
        self.seek += count;
        Ok(buffer)
    }

    async fn read_at(&self, offset: u64, count: u64) -> Result<Vec<u8>, Status> {
        let mut buffer = vec![0u8; count as usize];
        let count = self.file.read_at(offset, &mut buffer[..]).await?;
        buffer.truncate(count.try_into().unwrap());
        Ok(buffer)
    }

    async fn write(&mut self, data: Vec<u8>) -> Result<u64, Status> {
        if self.is_append {
            let (bytes, offset) = self.file.append(&data).await?;
            self.seek = offset;
            Ok(bytes)
        } else {
            let actual = self.write_at(self.seek, data).await?;
            self.seek += actual;
            Ok(actual)
        }
    }

    async fn write_at(&self, offset: u64, data: Vec<u8>) -> Result<u64, Status> {
        self.file.write_at(offset, &data).await
    }

    async fn seek(&mut self, offset: i64, origin: fio::SeekOrigin) -> Result<u64, Status> {
        let new_seek = match origin {
            fio::SeekOrigin::Start => u64::try_from(offset).ok(),
            fio::SeekOrigin::Current => self.seek.checked_add_signed(offset),
            fio::SeekOrigin::End => {
                let size = self.file.get_size().await?;
                size.checked_add_signed(offset)
            }
        };

        if let Some(new_seek) = new_seek {
            self.seek = new_seek;
            Ok(self.seek)
        } else {
            Err(Status::INVALID_ARGS)
        }
    }

    fn set_flags(&mut self, flags: fio::Flags) -> Result<(), Status> {
        self.is_append = flags.intersects(fio::Flags::FILE_APPEND);
        Ok(())
    }

    #[cfg(target_os = "fuchsia")]
    fn duplicate_stream(&self) -> Result<Option<zx::Stream>, Status> {
        Ok(None)
    }

    #[cfg(fuchsia_api_level_at_least = "HEAD")]
    fn current_seek(&self) -> u64 {
        self.seek
    }

    fn clone_connection(&self, options: FileOptions) -> Result<Self, Status> {
        self.file.will_clone();
        Ok(Self { file: OpenNode::new(self.file.clone()), seek: 0, is_append: options.is_append })
    }
}

pub struct RawIoConnection<T: 'static + File> {
    file: OpenNode<T>,
}

impl<T: 'static + File + RawFileIoConnection> RawIoConnection<T> {
    pub async fn create(
        scope: ExecutionScope,
        file: Arc<T>,
        options: impl ToFileOptions,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), Status> {
        let file = OpenNode::new(file);
        create_connection(
            scope,
            RawIoConnection { file },
            options.to_file_options()?,
            object_request,
        )
        .await
    }
}

impl<T: 'static + File + RawFileIoConnection> ConnectionCreator<T> for RawIoConnection<T> {
    fn create<'a>(
        scope: ExecutionScope,
        node: Arc<T>,
        protocols: impl crate::ProtocolsExt,
        object_request: ObjectRequestRef<'a>,
    ) -> impl Future<Output = Result<(), Status>> + 'a {
        Self::create(scope, node, protocols, object_request)
    }
}

impl<T: 'static + File> Deref for RawIoConnection<T> {
    type Target = OpenNode<T>;

    fn deref(&self) -> &Self::Target {
        &self.file
    }
}

impl<T: 'static + File> DerefMut for RawIoConnection<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.file
    }
}

impl<T: 'static + File + RawFileIoConnection> IoOpHandler for RawIoConnection<T> {
    async fn read(&mut self, count: u64) -> Result<Vec<u8>, Status> {
        self.file.read(count).await
    }

    async fn read_at(&self, offset: u64, count: u64) -> Result<Vec<u8>, Status> {
        self.file.read_at(offset, count).await
    }

    async fn write(&mut self, data: Vec<u8>) -> Result<u64, Status> {
        self.file.write(&data).await
    }

    async fn write_at(&self, offset: u64, data: Vec<u8>) -> Result<u64, Status> {
        self.file.write_at(offset, &data).await
    }

    async fn seek(&mut self, offset: i64, origin: fio::SeekOrigin) -> Result<u64, Status> {
        self.file.seek(offset, origin).await
    }

    fn set_flags(&mut self, flags: fio::Flags) -> Result<(), Status> {
        self.file.set_flags(flags)
    }

    #[cfg(target_os = "fuchsia")]
    fn duplicate_stream(&self) -> Result<Option<zx::Stream>, Status> {
        Ok(None)
    }

    fn clone_connection(&self, _options: FileOptions) -> Result<Self, Status> {
        self.file.will_clone();
        Ok(Self { file: OpenNode::new(self.file.clone()) })
    }
}

#[cfg(target_os = "fuchsia")]
mod stream_io {
    use super::*;
    pub trait GetVmo {
        /// True if the vmo is pager backed and the pager is serviced by the same executor as the
        /// `StreamIoConnection`.
        ///
        /// When true, stream operations that touch the contents of the vmo will be run on a
        /// separate thread pool to avoid deadlocks.
        const PAGER_ON_FIDL_EXECUTOR: bool = false;

        /// Returns the underlying VMO for the node.
        fn get_vmo(&self) -> &zx::Vmo;

        /// Returns the stream options to pass to [`zx::Stream::create`] for a connection opened
        /// with `options`.
        ///
        /// Implementations backed by a read-only VMO (such as verified files) can override this to
        /// omit `MODE_WRITE | MODE_APPEND` even when the connection allows mutable attributes or
        /// `PRIVATE_CLONE` mappings.
        fn stream_options(&self, options: &FileOptions) -> zx::StreamOptions {
            options.to_stream_options()
        }
    }

    /// Wrapper around a file that forwards `File` requests to `file` and
    /// `FileIo` requests to `stream`.
    pub struct StreamIoConnection<T: 'static + File + GetVmo> {
        /// File that requests will be forwarded to.
        file: OpenNode<T>,

        /// The stream backing the connection that all read, write, and seek calls are forwarded to.
        stream: TempClonable<zx::Stream>,
    }

    impl<T: 'static + File + GetVmo> Deref for StreamIoConnection<T> {
        type Target = OpenNode<T>;

        fn deref(&self) -> &Self::Target {
            &self.file
        }
    }

    impl<T: 'static + File + GetVmo> DerefMut for StreamIoConnection<T> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.file
        }
    }

    impl<T: 'static + File + GetVmo> StreamIoConnection<T> {
        /// Creates a stream-based file connection. A stream based file connection sends a zx::stream to
        /// clients that can be used for issuing read, write, and seek calls. Any read, write, and seek
        /// calls that continue to come in over FIDL will be forwarded to `stream` instead of being sent
        /// to `file`.
        pub async fn create(
            scope: ExecutionScope,
            file: Arc<T>,
            options: impl ToFileOptions,
            object_request: ObjectRequestRef<'_>,
        ) -> Result<(), Status> {
            let file = OpenNode::new(file);
            let options = options.to_file_options()?;
            let stream = TempClonable::new(zx::Stream::create(
                file.stream_options(&options),
                file.get_vmo(),
                0,
            )?);
            create_connection(scope, StreamIoConnection { file, stream }, options, object_request)
                .await
        }

        pub async fn create_with_stream(
            scope: ExecutionScope,
            file: Arc<T>,
            stream: zx::Stream,
            options: impl ToFileOptions,
            object_request: ObjectRequestRef<'_>,
        ) -> Result<(), Status> {
            let file = OpenNode::new(file);
            let options = options.to_file_options()?;
            let stream = TempClonable::new(stream);
            create_connection(scope, StreamIoConnection { file, stream }, options, object_request)
                .await
        }

        /// Similar to `create` but optimized for files whose implementation is synchronous and
        /// creating the connection is being done from a non-async context.
        pub fn create_sync(
            scope: ExecutionScope,
            file: Arc<T>,
            options: impl ToFileOptions,
            object_request: ObjectRequest,
        ) {
            run_synchronous_future_or_spawn(
                scope.clone(),
                object_request.handle_async(async |object_request| {
                    Self::create(scope, file, options, object_request).await
                }),
            )
        }

        /// Creates a [`ReplacementConnection`] that switches an active connection's FIDL request
        /// stream over to `file` (preserving `FileOptions` and seek position) and drops the
        /// previous file node immediately.
        #[cfg(fuchsia_api_level_at_least = "HEAD")]
        pub fn replacement(file: Arc<T>) -> ReplacementConnection {
            ReplacementConnection(Box::new(move |scope, options, seek| {
                let file = OpenNode::new(file);
                let stream = TempClonable::new(zx::Stream::create(
                    file.stream_options(&options),
                    file.get_vmo(),
                    seek,
                )?);
                let connection = FileConnection {
                    scope: scope.clone(),
                    file: StreamIoConnection { file, stream },
                    options,
                };
                Ok(PreparedReplacement(Some(Box::new(move |requests| {
                    scope.spawn(RequestListener::new(
                        TakeableStream(Some(requests)),
                        FileRequestHandler::Active(Tokenizable::new(connection)),
                    ));
                }))))
            }))
        }

        async fn maybe_unblock<F, R>(&self, f: F) -> R
        where
            F: FnOnce(&zx::Stream) -> R + Send + 'static,
            R: Send + 'static,
        {
            if T::PAGER_ON_FIDL_EXECUTOR {
                let stream = self.stream.temp_clone();
                unblock(move || f(&*stream)).await
            } else {
                f(&*self.stream)
            }
        }
    }

    impl<T: 'static + File + GetVmo> ConnectionCreator<T> for StreamIoConnection<T> {
        fn create<'a>(
            scope: ExecutionScope,
            node: Arc<T>,
            protocols: impl crate::ProtocolsExt,
            object_request: ObjectRequestRef<'a>,
        ) -> impl Future<Output = Result<(), Status>> + 'a {
            Self::create(scope, node, protocols, object_request)
        }
    }

    impl<T: 'static + File + GetVmo> IoOpHandler for StreamIoConnection<T> {
        async fn read(&mut self, count: u64) -> Result<Vec<u8>, Status> {
            self.maybe_unblock(move |stream| {
                stream.read_to_vec(zx::StreamReadOptions::empty(), count as usize)
            })
            .await
        }

        async fn read_at(&self, offset: u64, count: u64) -> Result<Vec<u8>, Status> {
            self.maybe_unblock(move |stream| {
                stream.read_at_to_vec(zx::StreamReadOptions::empty(), offset, count as usize)
            })
            .await
        }

        async fn write(&mut self, data: Vec<u8>) -> Result<u64, Status> {
            self.maybe_unblock(move |stream| {
                let actual = stream.write(zx::StreamWriteOptions::empty(), &data)?;
                Ok(actual as u64)
            })
            .await
        }

        async fn write_at(&self, offset: u64, data: Vec<u8>) -> Result<u64, Status> {
            self.maybe_unblock(move |stream| {
                let actual = stream.write_at(zx::StreamWriteOptions::empty(), offset, &data)?;
                Ok(actual as u64)
            })
            .await
        }

        async fn seek(&mut self, offset: i64, origin: fio::SeekOrigin) -> Result<u64, Status> {
            let position = match origin {
                fio::SeekOrigin::Start => {
                    if offset < 0 {
                        return Err(Status::INVALID_ARGS);
                    }
                    SeekFrom::Start(offset as u64)
                }
                fio::SeekOrigin::Current => SeekFrom::Current(offset),
                fio::SeekOrigin::End => SeekFrom::End(offset),
            };
            self.stream.seek(position)
        }

        fn set_flags(&mut self, flags: fio::Flags) -> Result<(), Status> {
            let append_mode = if flags.contains(fio::Flags::FILE_APPEND) { 1 } else { 0 };
            self.stream.set_mode_append(&append_mode)
        }

        fn duplicate_stream(&self) -> Result<Option<zx::Stream>, Status> {
            self.stream.duplicate_handle(zx::Rights::SAME_RIGHTS).map(|s| Some(s))
        }

        #[cfg(fuchsia_api_level_at_least = "HEAD")]
        fn current_seek(&self) -> u64 {
            self.stream.seek(SeekFrom::Current(0)).unwrap_or(0)
        }

        fn clone_connection(&self, options: FileOptions) -> Result<Self, Status> {
            let stream = TempClonable::new(zx::Stream::create(
                self.file.stream_options(&options),
                self.file.get_vmo(),
                0,
            )?);
            self.file.will_clone();
            Ok(Self { file: OpenNode::new(self.file.clone()), stream })
        }
    }
}

#[cfg(target_os = "fuchsia")]
pub use stream_io::*;

/// Return type for [`handle_request()`] functions.
enum ConnectionState {
    /// Connection is still alive.
    Alive,
    /// Connection have received Node::Close message and the [`handle_close`] method has been
    /// already called for this connection.
    Closed(fio::FileCloseResponder),
    /// Connection is being replaced by a new file connection after `EnableVerity`.
    #[cfg(fuchsia_api_level_at_least = "HEAD")]
    Replaced(fio::FileEnableVerityResponder, PreparedReplacement),
    /// Connection has been dropped by the peer or an error has occurred.  [`handle_close`] still
    /// need to be called (though it would not be able to report the status to the peer).
    Dropped,
}

/// Represents a FIDL connection to a file.
struct FileConnection<U> {
    /// Execution scope this connection and any async operations and connections it creates will
    /// use.
    scope: ExecutionScope,

    /// File this connection is associated with.
    file: U,

    /// Options for this connection.
    options: FileOptions,
}

impl<T: 'static + File, U: Deref<Target = OpenNode<T>> + DerefMut + IoOpHandler + Unpin>
    FileConnection<U>
{
    /// Handle a [`FileRequest`]. This function is responsible for handing all the file operations
    /// that operate on the connection-specific buffer.
    async fn handle_request(
        this: Pin<&mut Tokenizable<Self>>,
        req: fio::FileRequest,
    ) -> Result<ConnectionState, Error> {
        match req {
            fio::FileRequest::Clone { request, control_handle: _ } => {
                trace::duration!("storage", "File::Clone");
                this.as_mut().handle_clone(ServerEnd::new(request.into_channel()));
            }
            fio::FileRequest::Close { responder } => {
                return Ok(ConnectionState::Closed(responder));
            }
            #[cfg(not(target_os = "fuchsia"))]
            fio::FileRequest::Describe { responder } => {
                responder.send(fio::FileInfo { stream: None, ..Default::default() })?;
            }
            #[cfg(target_os = "fuchsia")]
            fio::FileRequest::Describe { responder } => {
                trace::duration!("storage", "File::Describe");
                let stream = this.file.duplicate_stream()?;
                responder.send(fio::FileInfo { stream, ..Default::default() })?;
            }
            #[cfg(fuchsia_api_level_at_least = "NEXT")]
            fio::FileRequest::DeprecatedLinkInto { dst_parent_token, dst, responder } => {
                async move {
                    responder.send(
                        this.as_mut()
                            .handle_link_into(
                                dst_parent_token,
                                dst,
                                fio::LinkIntoOptions::default(),
                            )
                            .await
                            .map_err(Status::into_raw),
                    )
                }
                .trace(trace::trace_future_args!("storage", "File::DeprecatedLinkInto"))
                .await?;
            }
            #[cfg(fuchsia_api_level_at_least = "NEXT")]
            fio::FileRequest::LinkInto { dst_parent_token, dst, options, responder } => {
                async move {
                    responder.send(
                        this.as_mut()
                            .handle_link_into(dst_parent_token, dst, options)
                            .await
                            .map_err(Status::into_raw),
                    )
                }
                .trace(trace::trace_future_args!("storage", "File::LinkInto"))
                .await?;
            }
            #[cfg(not(fuchsia_api_level_at_least = "NEXT"))]
            fio::FileRequest::LinkInto { dst_parent_token, dst, responder } => {
                async move {
                    responder.send(
                        this.as_mut()
                            .handle_link_into(dst_parent_token, dst)
                            .await
                            .map_err(Status::into_raw),
                    )
                }
                .trace(trace::trace_future_args!("storage", "File::LinkInto"))
                .await?;
            }
            fio::FileRequest::Sync { responder } => {
                async move {
                    responder.send(this.file.sync(SyncMode::Normal).await.map_err(Status::into_raw))
                }
                .trace(trace::trace_future_args!("storage", "File::Sync"))
                .await?;
            }
            fio::FileRequest::GetAttributes { query, responder } => {
                async move {
                    match this.handle_get_attributes(query).await {
                        Ok(attrs) => responder
                            .send(Ok((&attrs.mutable_attributes, &attrs.immutable_attributes))),
                        Err(status) => responder.send(Err(status.into_raw())),
                    }
                }
                .trace(trace::trace_future_args!("storage", "File::GetAttributes"))
                .await?;
            }
            fio::FileRequest::UpdateAttributes { payload, responder } => {
                async move {
                    let result = this
                        .as_mut()
                        .handle_update_attributes(payload)
                        .await
                        .map_err(Status::into_raw);
                    responder.send(result)
                }
                .trace(trace::trace_future_args!("storage", "File::UpdateAttributes"))
                .await?;
            }
            fio::FileRequest::ListExtendedAttributes { iterator, control_handle: _ } => {
                this.as_mut()
                    .handle_list_extended_attribute(iterator)
                    .trace(trace::trace_future_args!("storage", "File::ListExtendedAttributes"))
                    .await;
            }
            fio::FileRequest::GetExtendedAttribute { name, responder } => {
                async move {
                    let res = this
                        .as_mut()
                        .handle_get_extended_attribute(name)
                        .await
                        .map_err(Status::into_raw);
                    responder.send(res)
                }
                .trace(trace::trace_future_args!("storage", "File::GetExtendedAttribute"))
                .await?;
            }
            fio::FileRequest::SetExtendedAttribute { name, value, mode, responder } => {
                async move {
                    let res = this
                        .as_mut()
                        .handle_set_extended_attribute(name, value, mode)
                        .await
                        .map_err(Status::into_raw);
                    responder.send(res)
                }
                .trace(trace::trace_future_args!("storage", "File::SetExtendedAttribute"))
                .await?;
            }
            fio::FileRequest::RemoveExtendedAttribute { name, responder } => {
                async move {
                    let res = this
                        .as_mut()
                        .handle_remove_extended_attribute(name)
                        .await
                        .map_err(Status::into_raw);
                    responder.send(res)
                }
                .trace(trace::trace_future_args!("storage", "File::RemoveExtendedAttribute"))
                .await?;
            }
            #[cfg(fuchsia_api_level_at_least = "HEAD")]
            fio::FileRequest::EnableVerity { options, responder } => {
                return async move {
                    match this.as_mut().handle_enable_verity(options).await {
                        Ok(Some(replacement)) => {
                            Ok(ConnectionState::Replaced(responder, replacement))
                        }
                        Ok(None) => {
                            responder.send(Ok(()))?;
                            Ok(ConnectionState::Alive)
                        }
                        Err(status) => {
                            responder.send(Err(status.into_raw()))?;
                            Ok(ConnectionState::Alive)
                        }
                    }
                }
                .trace(trace::trace_future_args!("storage", "File::EnableVerity"))
                .await;
            }
            fio::FileRequest::Read { count, responder } => {
                let trace_args =
                    trace::trace_future_args!("storage", "File::Read", "bytes" => count);
                async move {
                    let result = this.as_mut().handle_read(count).await;
                    responder.send(result.as_deref().map_err(|s| s.into_raw()))
                }
                .trace(trace_args)
                .await?;
            }
            fio::FileRequest::ReadAt { offset, count, responder } => {
                let trace_args = trace::trace_future_args!(
                    "storage",
                    "File::ReadAt",
                    "offset" => offset,
                    "bytes" => count
                );
                async move {
                    let result = this.handle_read_at(offset, count).await;
                    responder.send(result.as_deref().map_err(|s| s.into_raw()))
                }
                .trace(trace_args)
                .await?;
            }
            fio::FileRequest::Write { data, responder } => {
                let trace_args =
                    trace::trace_future_args!("storage", "File::Write", "bytes" => data.len());
                async move {
                    let result = this.as_mut().handle_write(data).await;
                    responder.send(result.map_err(Status::into_raw))
                }
                .trace(trace_args)
                .await?;
            }
            fio::FileRequest::WriteAt { offset, data, responder } => {
                let trace_args = trace::trace_future_args!(
                    "storage",
                    "File::WriteAt",
                    "offset" => offset,
                    "bytes" => data.len()
                );
                async move {
                    let result = this.handle_write_at(offset, data).await;
                    responder.send(result.map_err(Status::into_raw))
                }
                .trace(trace_args)
                .await?;
            }
            fio::FileRequest::Seek { origin, offset, responder } => {
                async move {
                    let result = this.as_mut().handle_seek(offset, origin).await;
                    responder.send(result.map_err(Status::into_raw))
                }
                .trace(trace::trace_future_args!("storage", "File::Seek"))
                .await?;
            }
            fio::FileRequest::Resize { length, responder } => {
                async move {
                    let result = this.as_mut().handle_truncate(length).await;
                    responder.send(result.map_err(Status::into_raw))
                }
                .trace(trace::trace_future_args!("storage", "File::Resize"))
                .await?;
            }
            fio::FileRequest::GetFlags { responder } => {
                trace::duration!("storage", "File::GetFlags");
                responder.send(Ok(fio::Flags::from(&this.options)))?;
            }
            fio::FileRequest::SetFlags { flags, responder } => {
                trace::duration!("storage", "File::SetFlags");
                // The only supported flag is APPEND.
                if flags.is_empty() || flags == fio::Flags::FILE_APPEND {
                    let this = this.as_mut().get_mut();
                    let res = this.file.set_flags(flags);
                    if res.is_ok() {
                        this.options.is_append = flags.contains(fio::Flags::FILE_APPEND);
                    }
                    responder.send(res.map_err(Status::into_raw))?;
                } else {
                    responder.send(Err(Status::INVALID_ARGS.into_raw()))?;
                }
            }
            #[cfg(target_os = "fuchsia")]
            fio::FileRequest::GetBackingMemory { flags, responder } => {
                async move {
                    let result = this.as_mut().handle_get_backing_memory(flags).await;
                    responder.send(result.map_err(Status::into_raw))
                }
                .trace(trace::trace_future_args!("storage", "File::GetBackingMemory"))
                .await?;
            }

            #[cfg(not(target_os = "fuchsia"))]
            fio::FileRequest::GetBackingMemory { flags: _, responder } => {
                responder.send(Err(Status::NOT_SUPPORTED.into_raw()))?;
            }
            fio::FileRequest::AdvisoryLock { request: _, responder } => {
                trace::duration!("storage", "File::AdvisoryLock");
                responder.send(Err(Status::NOT_SUPPORTED.into_raw()))?;
            }
            fio::FileRequest::Query { responder } => {
                trace::duration!("storage", "File::Query");
                responder.send(fio::FileMarker::PROTOCOL_NAME.as_bytes())?;
            }
            fio::FileRequest::QueryFilesystem { responder } => {
                trace::duration!("storage", "File::QueryFilesystem");
                match this.file.query_filesystem() {
                    Err(status) => responder.send(status.into_raw(), None)?,
                    Ok(info) => responder.send(zx_status::sys::ZX_OK, Some(&info))?,
                }
            }
            #[cfg(fuchsia_api_level_at_least = "HEAD")]
            fio::FileRequest::Allocate { offset, length, mode, responder } => {
                async move {
                    let result = this.as_mut().handle_allocate(offset, length, mode).await;
                    responder.send(result.map_err(Status::into_raw))
                }
                .trace(trace::trace_future_args!("storage", "File::Allocate"))
                .await?;
            }
            #[cfg(fuchsia_api_level_at_least = "33")]
            fio::FileRequest::GetToken { responder } => {
                trace::duration!("storage", "File::GetToken");
                let res = match TokenRegistry::get_token(this.into_ref()) {
                    Ok(token) => Ok(token.into()),
                    Err(status) => Err(status.into_raw()),
                };
                responder.send(res)?;
            }
            fio::FileRequest::_UnknownMethod { .. } => (),
        }
        Ok(ConnectionState::Alive)
    }
    async fn handle_get_attributes(
        &self,
        query: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, Status> {
        if !self.options.rights.intersects(fio::Operations::GET_ATTRIBUTES) {
            return Err(Status::ACCESS_DENIED);
        }
        self.file.get_attributes(query).await
    }

    fn handle_clone(&mut self, server_end: ServerEnd<fio::FileMarker>) {
        let connection = match self.file.clone_connection(self.options) {
            Ok(file) => Self { scope: self.scope.clone(), file, options: self.options },
            Err(status) => {
                let _ = server_end.close_with_epitaph(status);
                return;
            }
        };
        self.scope.spawn(RequestListener::new(
            TakeableStream(Some(server_end.into_stream())),
            FileRequestHandler::Active(Tokenizable::new(connection)),
        ));
    }

    async fn handle_read(&mut self, count: u64) -> Result<Vec<u8>, Status> {
        if !self.options.rights.intersects(fio::Operations::READ_BYTES) {
            return Err(Status::BAD_HANDLE);
        }

        if count > fio::MAX_TRANSFER_SIZE {
            return Err(Status::OUT_OF_RANGE);
        }
        self.file.read(count).await
    }

    async fn handle_read_at(&self, offset: u64, count: u64) -> Result<Vec<u8>, Status> {
        if !self.options.rights.intersects(fio::Operations::READ_BYTES) {
            return Err(Status::BAD_HANDLE);
        }
        if count > fio::MAX_TRANSFER_SIZE {
            return Err(Status::OUT_OF_RANGE);
        }
        self.file.read_at(offset, count).await
    }

    async fn handle_write(&mut self, content: Vec<u8>) -> Result<u64, Status> {
        if !self.options.rights.intersects(fio::Operations::WRITE_BYTES) {
            return Err(Status::BAD_HANDLE);
        }
        self.file.write(content).await
    }

    async fn handle_write_at(&self, offset: u64, content: Vec<u8>) -> Result<u64, Status> {
        if !self.options.rights.intersects(fio::Operations::WRITE_BYTES) {
            return Err(Status::BAD_HANDLE);
        }

        self.file.write_at(offset, content).await
    }

    /// Move seek position to byte `offset` relative to the origin specified by `start`.
    async fn handle_seek(&mut self, offset: i64, origin: fio::SeekOrigin) -> Result<u64, Status> {
        if !self
            .options
            .rights
            .intersects(fio::Operations::READ_BYTES | fio::Operations::WRITE_BYTES)
        {
            return Err(Status::BAD_HANDLE);
        }
        self.file.seek(offset, origin).await
    }

    async fn handle_update_attributes(
        &mut self,
        attributes: fio::MutableNodeAttributes,
    ) -> Result<(), Status> {
        if !self.options.rights.intersects(fio::Operations::UPDATE_ATTRIBUTES) {
            return Err(Status::BAD_HANDLE);
        }

        self.file.update_attributes(attributes).await
    }

    #[cfg(fuchsia_api_level_at_least = "HEAD")]
    async fn handle_enable_verity(
        &mut self,
        options: fio::VerificationOptions,
    ) -> Result<Option<PreparedReplacement>, Status> {
        if !self.options.rights.intersects(fio::Operations::UPDATE_ATTRIBUTES) {
            return Err(Status::BAD_HANDLE);
        }
        match self.file.enable_verity(options).await? {
            Some(ReplacementConnection(prepare)) => {
                let seek = self.file.current_seek();

                // Verity is already enabled and the old node's VMO may already be detached, so if
                // creating the replacement connection fails we must still reply `Ok(())`, drop the
                // old node, and close the channel with an epitaph instead of leaving the connection
                // bound to the detached node.
                let prepared = match prepare(self.scope.clone(), self.options, seek) {
                    Ok(prepared) => prepared,
                    Err(status) => PreparedReplacement(Some(Box::new(move |requests| {
                        requests.control_handle().shutdown_with_epitaph(status);
                    }))),
                };
                Ok(Some(prepared))
            }
            None => Ok(None),
        }
    }

    async fn handle_truncate(&mut self, length: u64) -> Result<(), Status> {
        if !self.options.rights.intersects(fio::Operations::WRITE_BYTES) {
            return Err(Status::BAD_HANDLE);
        }

        self.file.truncate(length).await
    }

    #[cfg(target_os = "fuchsia")]
    async fn handle_get_backing_memory(&mut self, flags: fio::VmoFlags) -> Result<zx::Vmo, Status> {
        get_backing_memory_validate_flags(flags, self.options)?;
        self.file.get_backing_memory(flags).await
    }

    async fn handle_list_extended_attribute(
        &mut self,
        iterator: ServerEnd<fio::ExtendedAttributeIteratorMarker>,
    ) {
        if !self.options.rights.intersects(fio::Operations::READ_BYTES) {
            let _ = iterator.close_with_epitaph(Status::BAD_HANDLE);
            return;
        }
        let attributes = match self.file.list_extended_attributes().await {
            Ok(attributes) => attributes,
            Err(status) => {
                #[cfg(any(test, feature = "use_log"))]
                log::error!(status:?; "list extended attributes failed");
                #[allow(clippy::unnecessary_lazy_evaluations)]
                iterator.close_with_epitaph(status).unwrap_or_else(|_error| {
                    #[cfg(any(test, feature = "use_log"))]
                    log::error!(_error:?; "failed to send epitaph")
                });
                return;
            }
        };
        self.scope.spawn(extended_attributes_sender(iterator, attributes));
    }

    async fn handle_get_extended_attribute(
        &mut self,
        name: Vec<u8>,
    ) -> Result<fio::ExtendedAttributeValue, Status> {
        if !self.options.rights.intersects(fio::Operations::READ_BYTES) {
            return Err(Status::BAD_HANDLE);
        }
        let value = self.file.get_extended_attribute(name).await?;
        encode_extended_attribute_value(value)
    }

    async fn handle_set_extended_attribute(
        &mut self,
        name: Vec<u8>,
        value: fio::ExtendedAttributeValue,
        mode: fio::SetExtendedAttributeMode,
    ) -> Result<(), Status> {
        if !self.options.rights.intersects(fio::Operations::WRITE_BYTES) {
            return Err(Status::BAD_HANDLE);
        }
        if name.contains(&0) {
            return Err(Status::INVALID_ARGS);
        }
        let val = decode_extended_attribute_value(value)?;
        self.file.set_extended_attribute(name, val, mode).await
    }

    async fn handle_remove_extended_attribute(&mut self, name: Vec<u8>) -> Result<(), Status> {
        if !self.options.rights.intersects(fio::Operations::WRITE_BYTES) {
            return Err(Status::BAD_HANDLE);
        }
        self.file.remove_extended_attribute(name).await
    }

    async fn handle_link_into(
        &mut self,
        target_parent_token: flex_client::Event,
        target_name: String,
        #[cfg(fuchsia_api_level_at_least = "NEXT")] options: fio::LinkIntoOptions,
    ) -> Result<(), Status> {
        let target_name = Name::try_from(target_name).map_err(|_| Status::INVALID_ARGS)?;

        #[cfg(fuchsia_api_level_at_least = "HEAD")]
        if !self.options.is_linkable {
            return Err(Status::NOT_FOUND);
        }

        if !self.options.rights.contains(
            fio::Operations::READ_BYTES
                | fio::Operations::WRITE_BYTES
                | fio::Operations::GET_ATTRIBUTES
                | fio::Operations::UPDATE_ATTRIBUTES,
        ) {
            return Err(Status::ACCESS_DENIED);
        }

        let (target_parent, target_rights) = self
            .scope
            .token_registry()
            .get_owner_and_rights(target_parent_token.into())?
            .ok_or(Status::NOT_FOUND)?;

        if !target_rights.contains(fio::Rights::MODIFY_DIRECTORY) {
            return Err(Status::ACCESS_DENIED);
        }

        let target_parent = target_parent.into_mutable_directory().ok_or(Status::INVALID_ARGS)?;

        #[cfg(fuchsia_api_level_at_least = "NEXT")]
        return self.file.clone().link_into(target_parent, target_name, options).await;
        #[cfg(not(fuchsia_api_level_at_least = "NEXT"))]
        return self.file.clone().link_into(target_parent, target_name).await;
    }

    #[cfg(fuchsia_api_level_at_least = "HEAD")]
    async fn handle_allocate(
        &mut self,
        offset: u64,
        length: u64,
        mode: fio::AllocateMode,
    ) -> Result<(), Status> {
        if !self.options.rights.intersects(fio::Operations::WRITE_BYTES) {
            return Err(Status::BAD_HANDLE);
        }
        self.file.allocate(offset, length, mode).await
    }

    fn should_sync_before_close(&self) -> bool {
        self.options
            .rights
            .intersects(fio::Operations::WRITE_BYTES | fio::Operations::UPDATE_ATTRIBUTES)
    }
}

#[pin_project(project = FileRequestHandlerProj)]
enum FileRequestHandler<C: TokenInterface> {
    Active(#[pin] Tokenizable<C>),
    #[cfg(fuchsia_api_level_at_least = "HEAD")]
    Replaced(PreparedReplacement),
    Closed,
}

impl<T: 'static + File, U: Deref<Target = OpenNode<T>> + DerefMut + IoOpHandler + Unpin>
    RequestHandler<TakeableStream<fio::FileRequestStream>>
    for FileRequestHandler<FileConnection<U>>
{
    type Request = Result<fio::FileRequest, fidl::Error>;

    async fn handle_request(mut self: Pin<&mut Self>, request: Self::Request) -> ControlFlow<()> {
        let FileRequestHandlerProj::Active(this) = self.as_mut().project() else {
            unreachable!();
        };
        let Some(_guard) = this.scope.try_active_guard() else { return ControlFlow::Break(()) };
        let state = match request {
            Ok(request) => {
                FileConnection::handle_request(this, request)
                    .await
                    // Protocol level error.  Close the connection on any unexpected error.
                    // TODO: Send an epitaph.
                    .unwrap_or(ConnectionState::Dropped)
            }
            Err(_) => {
                // FIDL level error, such as invalid message format and alike.  Close the
                // connection on any unexpected error.
                // TODO: Send an epitaph.
                ConnectionState::Dropped
            }
        };
        match state {
            ConnectionState::Alive => ControlFlow::Continue(()),
            ConnectionState::Dropped => {
                let FileRequestHandlerProj::Active(this) = self.as_mut().project() else {
                    unreachable!();
                };
                if this.should_sync_before_close() {
                    let _ = this.file.sync(SyncMode::PreClose).await;
                }
                ControlFlow::Break(())
            }
            ConnectionState::Closed(responder) => {
                async move {
                    let FileRequestHandlerProj::Active(this) = self.as_mut().project() else {
                        unreachable!();
                    };
                    let _ = responder.send({
                        let result = if this.should_sync_before_close() {
                            this.file.sync(SyncMode::PreClose).await.map_err(Status::into_raw)
                        } else {
                            Ok(())
                        };

                        // The file gets closed when we drop the connection, so we should do that
                        // before sending the response.
                        self.set(FileRequestHandler::Closed);
                        result
                    });
                }
                .trace(trace::trace_future_args!("storage", "File::Close"))
                .await;
                ControlFlow::Break(())
            }
            #[cfg(fuchsia_api_level_at_least = "HEAD")]
            ConnectionState::Replaced(responder, replacement) => {
                // Drop the old connection (closing and releasing the old file node) before sending
                // the response and handing the request stream to the replacement connection.
                self.set(FileRequestHandler::Replaced(replacement));
                let _ = responder.send(Ok(()));
                ControlFlow::Break(())
            }
        }
    }

    #[cfg(fuchsia_api_level_at_least = "HEAD")]
    fn request_stopped(
        self: Pin<&mut Self>,
        mut stream: Pin<&mut TakeableStream<fio::FileRequestStream>>,
    ) {
        if let FileRequestHandlerProj::Replaced(replacement) = self.project()
            && let Some(spawn) = replacement.0.take()
            && let Some(requests) = stream.0.take()
        {
            spawn(requests);
        }
    }

    async fn stream_closed(self: Pin<&mut Self>) {
        let FileRequestHandlerProj::Active(this) = self.project() else {
            return;
        };
        if this.should_sync_before_close() {
            if let Some(_guard) = this.scope.try_active_guard() {
                let _ = this.file.sync(SyncMode::PreClose).await;
            }
        }
    }
}

impl<T: 'static + File, U: Deref<Target = OpenNode<T>> + 'static> TokenInterface
    for FileConnection<U>
{
    fn get_node(&self) -> TokenTarget {
        TokenTarget::Node((**self.file).clone())
    }

    fn get_rights(&self) -> fio::Rights {
        self.options.rights
    }

    fn token_registry(&self) -> &TokenRegistry {
        self.scope.token_registry()
    }
}

impl<T: 'static + File, U: Deref<Target = OpenNode<T>> + IoOpHandler> Representation
    for FileConnection<U>
{
    type Protocol = fio::FileMarker;

    async fn get_representation(
        &self,
        requested_attributes: fio::NodeAttributesQuery,
    ) -> Result<fio::Representation, Status> {
        // TODO(https://fxbug.dev/324112547): Add support for connecting as Node.
        Ok(fio::Representation::File(fio::FileInfo {
            is_append: Some(self.options.is_append),
            #[cfg(target_os = "fuchsia")]
            stream: self.file.duplicate_stream()?,
            #[cfg(not(target_os = "fuchsia"))]
            stream: None,
            attributes: if requested_attributes.is_empty() {
                None
            } else {
                Some(self.file.get_attributes(requested_attributes).await?)
            },
            ..Default::default()
        }))
    }

    #[cfg(any(fuchsia_api_level_at_least = "PLATFORM", not(fuchsia_api_level_at_least = "32")))]
    async fn node_info(&self) -> Result<fio::NodeInfoDeprecated, Status> {
        #[cfg(target_os = "fuchsia")]
        let stream = self.file.duplicate_stream()?;
        #[cfg(not(target_os = "fuchsia"))]
        let stream = None;
        Ok(fio::NodeInfoDeprecated::File(fio::FileObject { event: None, stream }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToObjectRequest;
    use crate::directory::entry::{EntryInfo, GetEntryInfo};
    use crate::node::Node;
    use assert_matches::assert_matches;
    use fuchsia_sync::Mutex;
    use futures::prelude::*;

    const RIGHTS_R: fio::Operations =
        fio::Operations::READ_BYTES.union(fio::Operations::GET_ATTRIBUTES);
    const RIGHTS_W: fio::Operations =
        fio::Operations::WRITE_BYTES.union(fio::Operations::UPDATE_ATTRIBUTES);
    const RIGHTS_RW: fio::Operations = fio::Operations::READ_BYTES
        .union(fio::Operations::WRITE_BYTES)
        .union(fio::Operations::GET_ATTRIBUTES)
        .union(fio::Operations::UPDATE_ATTRIBUTES);

    // These are shorthand for the flags we get back from get_flags for various permissions. We
    // can't use the fio::PERM_ aliases directly - they include more flags than just these, because
    // get_flags returns the union of those and the actual abilities of the node (in this case, a
    // file).
    const FLAGS_R: fio::Flags = fio::Flags::PERM_READ_BYTES.union(fio::Flags::PERM_GET_ATTRIBUTES);
    const FLAGS_W: fio::Flags =
        fio::Flags::PERM_WRITE_BYTES.union(fio::Flags::PERM_UPDATE_ATTRIBUTES);
    const FLAGS_RW: fio::Flags = FLAGS_R.union(FLAGS_W);

    #[derive(Debug, PartialEq)]
    enum FileOperation {
        Init {
            options: FileOptions,
        },
        ReadAt {
            offset: u64,
            count: u64,
        },
        WriteAt {
            offset: u64,
            content: Vec<u8>,
        },
        Append {
            content: Vec<u8>,
        },
        Truncate {
            length: u64,
        },
        #[cfg(fuchsia_api_level_at_least = "HEAD")]
        Allocate {
            offset: u64,
            length: u64,
            mode: fio::AllocateMode,
        },
        #[cfg(fuchsia_api_level_at_least = "HEAD")]
        EnableVerity {
            options: fio::VerificationOptions,
        },
        #[cfg(target_os = "fuchsia")]
        GetBackingMemory {
            flags: fio::VmoFlags,
        },
        GetSize,
        GetAttributes {
            query: fio::NodeAttributesQuery,
        },
        UpdateAttributes {
            attrs: fio::MutableNodeAttributes,
        },
        Close,
        Sync,
    }

    type MockCallbackType = Box<dyn Fn(&FileOperation) -> Result<(), Status> + Sync + Send>;
    /// A fake file that just tracks what calls `FileConnection` makes on it.
    struct MockFile {
        /// The list of operations that have been called.
        operations: Mutex<Vec<FileOperation>>,
        /// Callback used to determine how to respond to given operation.
        callback: MockCallbackType,
        /// Only used for get_size/get_attributes
        file_size: u64,
        #[cfg(target_os = "fuchsia")]
        /// VMO if using streams.
        vmo: zx::Vmo,
        #[cfg(all(target_os = "fuchsia", fuchsia_api_level_at_least = "HEAD"))]
        replacement_on_verity: Mutex<Option<Arc<MockFile>>>,
    }

    const MOCK_FILE_SIZE: u64 = 256;
    const MOCK_FILE_ID: u64 = 10;
    const MOCK_FILE_LINKS: u64 = 2;
    const MOCK_FILE_CREATION_TIME: u64 = 10;
    const MOCK_FILE_MODIFICATION_TIME: u64 = 100;
    impl MockFile {
        fn new(callback: MockCallbackType) -> Arc<Self> {
            Arc::new(MockFile {
                operations: Mutex::new(Vec::new()),
                callback,
                file_size: MOCK_FILE_SIZE,
                #[cfg(target_os = "fuchsia")]
                vmo: zx::NullableHandle::invalid().into(),
                #[cfg(all(target_os = "fuchsia", fuchsia_api_level_at_least = "HEAD"))]
                replacement_on_verity: Mutex::new(None),
            })
        }

        #[cfg(target_os = "fuchsia")]
        fn new_with_vmo(callback: MockCallbackType, vmo: zx::Vmo) -> Arc<Self> {
            Arc::new(MockFile {
                operations: Mutex::new(Vec::new()),
                callback,
                file_size: MOCK_FILE_SIZE,
                vmo,
                #[cfg(all(target_os = "fuchsia", fuchsia_api_level_at_least = "HEAD"))]
                replacement_on_verity: Mutex::new(None),
            })
        }

        fn handle_operation(&self, operation: FileOperation) -> Result<(), Status> {
            let result = (self.callback)(&operation);
            self.operations.lock().push(operation);
            result
        }
    }

    impl GetEntryInfo for MockFile {
        fn entry_info(&self) -> EntryInfo {
            EntryInfo::new(MOCK_FILE_ID, fio::DirentType::File)
        }
    }

    impl Node for MockFile {
        async fn get_attributes(
            &self,
            query: fio::NodeAttributesQuery,
        ) -> Result<fio::NodeAttributes2, Status> {
            self.handle_operation(FileOperation::GetAttributes { query })?;
            Ok(attributes!(
                query,
                Mutable {
                    creation_time: MOCK_FILE_CREATION_TIME,
                    modification_time: MOCK_FILE_MODIFICATION_TIME,
                },
                Immutable {
                    protocols: fio::NodeProtocolKinds::FILE,
                    abilities: fio::Operations::GET_ATTRIBUTES
                        | fio::Operations::UPDATE_ATTRIBUTES
                        | fio::Operations::READ_BYTES
                        | fio::Operations::WRITE_BYTES,
                    content_size: self.file_size,
                    storage_size: 2 * self.file_size,
                    link_count: MOCK_FILE_LINKS,
                    id: MOCK_FILE_ID,
                }
            ))
        }

        fn close(self: Arc<Self>) {
            let _ = self.handle_operation(FileOperation::Close);
        }
    }

    impl File for MockFile {
        fn writable(&self) -> bool {
            true
        }

        async fn open_file(&self, options: &FileOptions) -> Result<(), Status> {
            self.handle_operation(FileOperation::Init { options: *options })?;
            Ok(())
        }

        async fn truncate(&self, length: u64) -> Result<(), Status> {
            self.handle_operation(FileOperation::Truncate { length })
        }

        #[cfg(fuchsia_api_level_at_least = "HEAD")]
        async fn allocate(
            &self,
            offset: u64,
            length: u64,
            mode: fio::AllocateMode,
        ) -> Result<(), Status> {
            self.handle_operation(FileOperation::Allocate { offset, length, mode })
        }

        #[cfg(fuchsia_api_level_at_least = "HEAD")]
        async fn enable_verity(
            &self,
            options: fio::VerificationOptions,
        ) -> Result<Option<ReplacementConnection>, Status> {
            self.handle_operation(FileOperation::EnableVerity { options })?;
            #[cfg(target_os = "fuchsia")]
            if let Some(replacement) = self.replacement_on_verity.lock().take() {
                return Ok(Some(StreamIoConnection::replacement(replacement)));
            }
            Ok(None)
        }

        #[cfg(target_os = "fuchsia")]
        async fn get_backing_memory(&self, flags: fio::VmoFlags) -> Result<zx::Vmo, Status> {
            self.handle_operation(FileOperation::GetBackingMemory { flags })?;
            Err(Status::NOT_SUPPORTED)
        }

        async fn get_size(&self) -> Result<u64, Status> {
            self.handle_operation(FileOperation::GetSize)?;
            Ok(self.file_size)
        }

        async fn update_attributes(&self, attrs: fio::MutableNodeAttributes) -> Result<(), Status> {
            self.handle_operation(FileOperation::UpdateAttributes { attrs })?;
            Ok(())
        }

        async fn sync(&self, _mode: SyncMode) -> Result<(), Status> {
            self.handle_operation(FileOperation::Sync)
        }
    }

    impl FileIo for MockFile {
        async fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<u64, Status> {
            let count = buffer.len() as u64;
            self.handle_operation(FileOperation::ReadAt { offset, count })?;

            // Return data as if we were a file with 0..255 repeated endlessly.
            let mut i = offset;
            buffer.fill_with(|| {
                let v = (i % 256) as u8;
                i += 1;
                v
            });
            Ok(count)
        }

        async fn write_at(&self, offset: u64, content: &[u8]) -> Result<u64, Status> {
            self.handle_operation(FileOperation::WriteAt { offset, content: content.to_vec() })?;
            Ok(content.len() as u64)
        }

        async fn append(&self, content: &[u8]) -> Result<(u64, u64), Status> {
            self.handle_operation(FileOperation::Append { content: content.to_vec() })?;
            Ok((content.len() as u64, self.file_size + content.len() as u64))
        }
    }

    #[cfg(target_os = "fuchsia")]
    impl GetVmo for MockFile {
        fn get_vmo(&self) -> &zx::Vmo {
            &self.vmo
        }

        fn stream_options(&self, options: &FileOptions) -> zx::StreamOptions {
            let mut stream_opts = options.to_stream_options();
            if let Ok(info) = self.vmo.basic_info()
                && !info.rights.contains(zx::Rights::WRITE)
            {
                stream_opts -= zx::StreamOptions::MODE_WRITE | zx::StreamOptions::MODE_APPEND;
            }
            stream_opts
        }
    }

    /// Only the init operation will succeed, all others fail.
    fn only_allow_init(op: &FileOperation) -> Result<(), Status> {
        match op {
            FileOperation::Init { .. } => Ok(()),
            _ => Err(Status::IO),
        }
    }

    /// All operations succeed.
    fn always_succeed_callback(_op: &FileOperation) -> Result<(), Status> {
        Ok(())
    }

    struct TestEnv {
        pub file: Arc<MockFile>,
        pub proxy: fio::FileProxy,
        pub scope: ExecutionScope,
    }

    fn init_mock_file(callback: MockCallbackType, flags: fio::Flags) -> TestEnv {
        let file = MockFile::new(callback);
        #[cfg(feature = "fdomain")]
        let scope = crate::execution_scope::ExecutionScope::new(flex_local::local_client_empty());
        #[cfg(not(feature = "fdomain"))]
        let scope = crate::execution_scope::ExecutionScope::new();

        let (proxy, server_end) = scope.domain().create_proxy::<fio::FileMarker>();

        flags.to_object_request(server_end).create_connection_sync::<FidlIoConnection<_>, _>(
            scope.clone(),
            file.clone(),
            flags,
        );

        TestEnv { file, proxy, scope }
    }

    #[fuchsia::test]
    async fn test_open_flag_truncate() {
        let env = init_mock_file(
            Box::new(always_succeed_callback),
            fio::PERM_WRITABLE | fio::Flags::FILE_TRUNCATE,
        );
        // Do a no-op sync() to make sure that the open has finished.
        let () = env.proxy.sync().await.unwrap().map_err(Status::err_from_raw).unwrap();
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_W, is_append: false, is_linkable: true }
                },
                FileOperation::Truncate { length: 0 },
                FileOperation::Sync,
            ]
        );
    }

    #[fuchsia::test]
    async fn test_close_succeeds() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let () = env.proxy.close().await.unwrap().map_err(Status::err_from_raw).unwrap();

        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },
                FileOperation::Close {},
            ]
        );
    }

    #[fuchsia::test]
    async fn test_close_fails() {
        let env =
            init_mock_file(Box::new(only_allow_init), fio::PERM_READABLE | fio::PERM_WRITABLE);
        let status = env.proxy.close().await.unwrap().map_err(Status::err_from_raw);
        assert_eq!(status, Err(Status::IO));

        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_RW, is_append: false, is_linkable: true }
                },
                FileOperation::Sync,
                FileOperation::Close,
            ]
        );
    }

    #[fuchsia::test]
    async fn test_close_called_when_dropped() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let _ = env.proxy.sync().await;
        std::mem::drop(env.proxy);
        env.scope.shutdown();
        env.scope.wait().await;
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },
                FileOperation::Sync,
                FileOperation::Close,
            ]
        );
    }

    #[fuchsia::test]
    async fn test_query() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let protocol = env.proxy.query().await.unwrap();
        assert_eq!(protocol, fio::FileMarker::PROTOCOL_NAME.as_bytes());
    }

    #[fuchsia::test]
    async fn test_get_attributes() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let (mutable_attributes, immutable_attributes) = env
            .proxy
            .get_attributes(fio::NodeAttributesQuery::all())
            .await
            .unwrap()
            .map_err(Status::err_from_raw)
            .unwrap();
        let expected = attributes!(
            fio::NodeAttributesQuery::all(),
            Mutable {
                creation_time: MOCK_FILE_CREATION_TIME,
                modification_time: MOCK_FILE_MODIFICATION_TIME,
            },
            Immutable {
                protocols: fio::NodeProtocolKinds::FILE,
                abilities: fio::Operations::GET_ATTRIBUTES
                    | fio::Operations::UPDATE_ATTRIBUTES
                    | fio::Operations::READ_BYTES
                    | fio::Operations::WRITE_BYTES,
                content_size: MOCK_FILE_SIZE,
                storage_size: 2 * MOCK_FILE_SIZE,
                link_count: MOCK_FILE_LINKS,
                id: MOCK_FILE_ID,
            }
        );
        assert_eq!(mutable_attributes, expected.mutable_attributes);
        assert_eq!(immutable_attributes, expected.immutable_attributes);

        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },
                FileOperation::GetAttributes { query: fio::NodeAttributesQuery::all() }
            ]
        );
    }

    #[fuchsia::test]
    async fn test_getbuffer() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let result = env
            .proxy
            .get_backing_memory(fio::VmoFlags::READ)
            .await
            .unwrap()
            .map_err(Status::err_from_raw);
        assert_eq!(result, Err(Status::NOT_SUPPORTED));
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },
                #[cfg(target_os = "fuchsia")]
                FileOperation::GetBackingMemory { flags: fio::VmoFlags::READ },
            ]
        );
    }

    #[fuchsia::test]
    async fn test_getbuffer_no_perms() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::Flags::empty());
        let result = env
            .proxy
            .get_backing_memory(fio::VmoFlags::READ)
            .await
            .unwrap()
            .map_err(Status::err_from_raw);
        // On Target this is ACCESS_DENIED, on host this is NOT_SUPPORTED
        #[cfg(target_os = "fuchsia")]
        assert_eq!(result, Err(Status::ACCESS_DENIED));
        #[cfg(not(target_os = "fuchsia"))]
        assert_eq!(result, Err(Status::NOT_SUPPORTED));
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![FileOperation::Init {
                options: FileOptions {
                    rights: fio::Operations::empty(),
                    is_append: false,
                    is_linkable: true
                }
            },]
        );
    }

    #[fuchsia::test]
    async fn test_getbuffer_vmo_exec_requires_right_executable() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let result = env
            .proxy
            .get_backing_memory(fio::VmoFlags::EXECUTE)
            .await
            .unwrap()
            .map_err(Status::err_from_raw);
        // On Target this is ACCESS_DENIED, on host this is NOT_SUPPORTED
        #[cfg(target_os = "fuchsia")]
        assert_eq!(result, Err(Status::ACCESS_DENIED));
        #[cfg(not(target_os = "fuchsia"))]
        assert_eq!(result, Err(Status::NOT_SUPPORTED));
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![FileOperation::Init {
                options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
            },]
        );
    }

    #[fuchsia::test]
    async fn test_get_flags() {
        let env = init_mock_file(
            Box::new(always_succeed_callback),
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FILE_TRUNCATE,
        );
        let flags = env.proxy.get_flags().await.unwrap().map_err(Status::err_from_raw).unwrap();
        // Flags::FILE_TRUNCATE should get stripped because it only applies at open time.
        assert_eq!(flags, FLAGS_RW | fio::Flags::PROTOCOL_FILE);
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_RW, is_append: false, is_linkable: true }
                },
                FileOperation::Truncate { length: 0 }
            ]
        );
    }

    #[fuchsia::test]
    async fn test_open_flag_send_representation() {
        let env = init_mock_file(
            Box::new(always_succeed_callback),
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_SEND_REPRESENTATION,
        );
        let event = env.proxy.take_event_stream().try_next().await.unwrap();
        match event {
            Some(fio::FileEvent::OnRepresentation { payload }) => {
                assert_eq!(
                    payload,
                    fio::Representation::File(fio::FileInfo {
                        is_append: Some(false),
                        ..Default::default()
                    })
                );
            }
            e => panic!(
                "Expected OnRepresentation event with fio::Representation::File, got {:?}",
                e
            ),
        }
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![FileOperation::Init {
                options: FileOptions { rights: RIGHTS_RW, is_append: false, is_linkable: true },
            }]
        );
    }

    #[fuchsia::test]
    async fn test_read_succeeds() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let data = env.proxy.read(10).await.unwrap().map_err(Status::err_from_raw).unwrap();
        assert_eq!(data, vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);

        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },
                FileOperation::ReadAt { offset: 0, count: 10 },
            ]
        );
    }

    #[fuchsia::test]
    async fn test_read_not_readable() {
        let env = init_mock_file(Box::new(only_allow_init), fio::PERM_WRITABLE);
        let result = env.proxy.read(10).await.unwrap().map_err(Status::err_from_raw);
        assert_eq!(result, Err(Status::BAD_HANDLE));
    }

    #[fuchsia::test]
    async fn test_read_validates_count() {
        let env = init_mock_file(Box::new(only_allow_init), fio::PERM_READABLE);
        let result =
            env.proxy.read(fio::MAX_TRANSFER_SIZE + 1).await.unwrap().map_err(Status::err_from_raw);
        assert_eq!(result, Err(Status::OUT_OF_RANGE));
    }

    #[fuchsia::test]
    async fn test_read_at_succeeds() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let data = env.proxy.read_at(5, 10).await.unwrap().map_err(Status::err_from_raw).unwrap();
        assert_eq!(data, vec![10, 11, 12, 13, 14]);

        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },
                FileOperation::ReadAt { offset: 10, count: 5 },
            ]
        );
    }

    #[fuchsia::test]
    async fn test_read_at_validates_count() {
        let env = init_mock_file(Box::new(only_allow_init), fio::PERM_READABLE);
        let result = env
            .proxy
            .read_at(fio::MAX_TRANSFER_SIZE + 1, 0)
            .await
            .unwrap()
            .map_err(Status::err_from_raw);
        assert_eq!(result, Err(Status::OUT_OF_RANGE));
    }

    #[fuchsia::test]
    async fn test_seek_start() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let offset = env
            .proxy
            .seek(fio::SeekOrigin::Start, 10)
            .await
            .unwrap()
            .map_err(Status::err_from_raw)
            .unwrap();
        assert_eq!(offset, 10);

        let data = env.proxy.read(1).await.unwrap().map_err(Status::err_from_raw).unwrap();
        assert_eq!(data, vec![10]);
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },
                FileOperation::ReadAt { offset: 10, count: 1 },
            ]
        );
    }

    #[fuchsia::test]
    async fn test_seek_cur() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let offset = env
            .proxy
            .seek(fio::SeekOrigin::Start, 10)
            .await
            .unwrap()
            .map_err(Status::err_from_raw)
            .unwrap();
        assert_eq!(offset, 10);

        let offset = env
            .proxy
            .seek(fio::SeekOrigin::Current, -2)
            .await
            .unwrap()
            .map_err(Status::err_from_raw)
            .unwrap();
        assert_eq!(offset, 8);

        let data = env.proxy.read(1).await.unwrap().map_err(Status::err_from_raw).unwrap();
        assert_eq!(data, vec![8]);
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },
                FileOperation::ReadAt { offset: 8, count: 1 },
            ]
        );
    }

    #[fuchsia::test]
    async fn test_seek_before_start() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let initial = env
            .proxy
            .seek(fio::SeekOrigin::Start, 2)
            .await
            .expect("seek FIDL failed")
            .map_err(Status::err_from_raw)
            .expect("initial seek failed");
        assert_eq!(initial, 2);

        for (origin, offset) in [
            (fio::SeekOrigin::Start, -1),
            (fio::SeekOrigin::Start, i64::MIN),
            (fio::SeekOrigin::Current, -4),
        ] {
            let result = env
                .proxy
                .seek(origin, offset)
                .await
                .expect("seek FIDL failed")
                .map_err(Status::err_from_raw);
            assert_eq!(result, Err(Status::INVALID_ARGS));

            let pos = env
                .proxy
                .seek(fio::SeekOrigin::Current, 0)
                .await
                .expect("seek FIDL failed")
                .map_err(Status::err_from_raw)
                .expect("seek query failed");
            assert_eq!(pos, 2);
        }
    }

    #[fuchsia::test]
    async fn test_seek_end() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let offset = env
            .proxy
            .seek(fio::SeekOrigin::End, -4)
            .await
            .unwrap()
            .map_err(Status::err_from_raw)
            .unwrap();
        assert_eq!(offset, MOCK_FILE_SIZE - 4);

        let data = env.proxy.read(1).await.unwrap().map_err(Status::err_from_raw).unwrap();
        assert_eq!(data, vec![(offset % 256) as u8]);
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },
                FileOperation::GetSize, // for the seek
                FileOperation::ReadAt { offset, count: 1 },
            ]
        );
    }

    #[fuchsia::test]
    async fn test_seek_requires_read_or_write() {
        let env = init_mock_file(
            Box::new(always_succeed_callback),
            fio::Flags::PERM_GET_ATTRIBUTES | fio::Flags::PERM_UPDATE_ATTRIBUTES,
        );
        for origin in [fio::SeekOrigin::Start, fio::SeekOrigin::Current, fio::SeekOrigin::End] {
            let result = env
                .proxy
                .seek(origin, 0)
                .await
                .expect("seek FIDL failed")
                .map_err(Status::err_from_raw);
            assert_eq!(result, Err(Status::BAD_HANDLE));
        }
        assert_matches!(&env.file.operations.lock()[..], [FileOperation::Init { .. }]);

        let env = init_mock_file(Box::new(always_succeed_callback), fio::Flags::PERM_WRITE_BYTES);
        let offset = env
            .proxy
            .seek(fio::SeekOrigin::Start, 10)
            .await
            .expect("seek FIDL failed")
            .map_err(Status::err_from_raw)
            .expect("seek with WRITE_BYTES failed");
        assert_eq!(offset, 10);
    }

    #[fuchsia::test]
    async fn test_update_attributes() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_WRITABLE);
        let attributes = fio::MutableNodeAttributes {
            creation_time: Some(40000),
            modification_time: Some(100000),
            mode: Some(1),
            ..Default::default()
        };
        let () = env
            .proxy
            .update_attributes(&attributes)
            .await
            .unwrap()
            .map_err(Status::err_from_raw)
            .unwrap();

        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_W, is_append: false, is_linkable: true }
                },
                FileOperation::UpdateAttributes { attrs: attributes },
            ]
        );
    }

    #[fuchsia::test]
    async fn test_set_flags() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_WRITABLE);
        env.proxy
            .set_flags(fio::Flags::FILE_APPEND)
            .await
            .unwrap()
            .map_err(Status::err_from_raw)
            .unwrap();
        let flags = env.proxy.get_flags().await.unwrap().map_err(Status::err_from_raw).unwrap();
        assert_eq!(flags, FLAGS_W | fio::Flags::FILE_APPEND | fio::Flags::PROTOCOL_FILE);
    }

    #[fuchsia::test]
    async fn test_sync() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::Flags::empty());
        let () = env.proxy.sync().await.unwrap().map_err(Status::err_from_raw).unwrap();
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions {
                        rights: fio::Operations::empty(),
                        is_append: false,
                        is_linkable: true
                    }
                },
                FileOperation::Sync
            ]
        );
    }

    #[fuchsia::test]
    async fn test_resize() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_WRITABLE);
        let () = env.proxy.resize(10).await.unwrap().map_err(Status::err_from_raw).unwrap();
        let events = env.file.operations.lock();
        assert_matches!(
            &events[..],
            [
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_W, is_append: false, is_linkable: true }
                },
                FileOperation::Truncate { length: 10 },
            ]
        );
    }

    #[fuchsia::test]
    async fn test_resize_no_perms() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let result = env.proxy.resize(10).await.unwrap().map_err(Status::err_from_raw);
        assert_eq!(result, Err(Status::BAD_HANDLE));
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![FileOperation::Init {
                options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
            },]
        );
    }

    #[cfg(fuchsia_api_level_at_least = "HEAD")]
    #[fuchsia::test]
    async fn test_allocate() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_WRITABLE);
        let () = env
            .proxy
            .allocate(0, 10, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(Status::err_from_raw)
            .unwrap();
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_W, is_append: false, is_linkable: true }
                },
                FileOperation::Allocate { offset: 0, length: 10, mode: fio::AllocateMode::empty() },
            ]
        );
    }

    #[cfg(fuchsia_api_level_at_least = "HEAD")]
    #[fuchsia::test]
    async fn test_allocate_no_perms() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let result = env
            .proxy
            .allocate(0, 10, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(Status::err_from_raw);
        assert_eq!(result, Err(Status::BAD_HANDLE));
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![FileOperation::Init {
                options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
            },]
        );
    }

    #[fuchsia::test]
    async fn test_write() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_WRITABLE);
        let data = "Hello, world!".as_bytes();
        let count = env.proxy.write(data).await.unwrap().map_err(Status::err_from_raw).unwrap();
        assert_eq!(count, data.len() as u64);
        let events = env.file.operations.lock();
        assert_matches!(
            &events[..],
            [
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_W, is_append: false, is_linkable: true }
                },
                FileOperation::WriteAt { offset: 0, .. },
            ]
        );
        if let FileOperation::WriteAt { content, .. } = &events[1] {
            assert_eq!(content.as_slice(), data);
        } else {
            unreachable!();
        }
    }

    #[fuchsia::test]
    async fn test_write_no_perms() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let data = "Hello, world!".as_bytes();
        let result = env.proxy.write(data).await.unwrap().map_err(Status::err_from_raw);
        assert_eq!(result, Err(Status::BAD_HANDLE));
        let events = env.file.operations.lock();
        assert_eq!(
            *events,
            vec![FileOperation::Init {
                options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
            },]
        );
    }

    #[fuchsia::test]
    async fn test_write_at() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_WRITABLE);
        let data = "Hello, world!".as_bytes();
        let count =
            env.proxy.write_at(data, 10).await.unwrap().map_err(Status::err_from_raw).unwrap();
        assert_eq!(count, data.len() as u64);
        let events = env.file.operations.lock();
        assert_matches!(
            &events[..],
            [
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_W, is_append: false, is_linkable: true }
                },
                FileOperation::WriteAt { offset: 10, .. },
            ]
        );
        if let FileOperation::WriteAt { content, .. } = &events[1] {
            assert_eq!(content.as_slice(), data);
        } else {
            unreachable!();
        }
    }

    #[fuchsia::test]
    async fn test_append() {
        let env = init_mock_file(
            Box::new(always_succeed_callback),
            fio::PERM_WRITABLE | fio::Flags::FILE_APPEND,
        );
        let data = "Hello, world!".as_bytes();
        let count = env.proxy.write(data).await.unwrap().map_err(Status::err_from_raw).unwrap();
        assert_eq!(count, data.len() as u64);
        let offset = env
            .proxy
            .seek(fio::SeekOrigin::Current, 0)
            .await
            .unwrap()
            .map_err(Status::err_from_raw)
            .unwrap();
        assert_eq!(offset, MOCK_FILE_SIZE + data.len() as u64);
        let events = env.file.operations.lock();
        assert_matches!(
            &events[..],
            [
                FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_W, is_append: true, .. }
                },
                FileOperation::Append { .. }
            ]
        );
        if let FileOperation::Append { content } = &events[1] {
            assert_eq!(content.as_slice(), data);
        } else {
            unreachable!();
        }
    }

    #[cfg(not(feature = "fdomain"))]
    #[fuchsia::test]
    async fn test_get_token() {
        let env = init_mock_file(Box::new(always_succeed_callback), fio::PERM_READABLE);
        let token = env.proxy.get_token().await.unwrap().map_err(Status::err_from_raw).unwrap();
        let (node, rights) = env
            .scope
            .token_registry()
            .get_owner_and_rights(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into())
            .unwrap()
            .unwrap();
        let node = node.into_node();
        assert_eq!(Arc::as_ptr(&env.file) as *const (), Arc::as_ptr(&node) as *const ());
        assert_eq!(rights, RIGHTS_R);

        // Closing the file connection should unregister the token.
        let () = env.proxy.close().await.unwrap().map_err(Status::err_from_raw).unwrap();
        assert!(env.scope.token_registry().get_owner_and_rights(token.into()).unwrap().is_none());
    }

    #[cfg(target_os = "fuchsia")]
    mod stream_tests {
        use super::*;

        fn init_mock_stream_file(vmo: zx::Vmo, flags: fio::Flags) -> TestEnv {
            let file = MockFile::new_with_vmo(Box::new(always_succeed_callback), vmo);
            #[cfg(feature = "fdomain")]
            let scope =
                crate::execution_scope::ExecutionScope::new(flex_local::local_client_empty());
            #[cfg(not(feature = "fdomain"))]
            let scope = crate::execution_scope::ExecutionScope::new();

            let (proxy, server_end) = scope.domain().create_proxy::<fio::FileMarker>();

            let cloned_file = file.clone();
            let cloned_scope = scope.clone();

            flags.to_object_request(server_end).create_connection_sync::<StreamIoConnection<_>, _>(
                cloned_scope,
                cloned_file,
                flags,
            );

            TestEnv { file, proxy, scope }
        }

        #[fuchsia::test]
        async fn test_stream_describe() {
            const VMO_CONTENTS: &[u8] = b"hello there";
            let vmo = zx::Vmo::create(VMO_CONTENTS.len() as u64).unwrap();
            vmo.write(VMO_CONTENTS, 0).unwrap();
            let flags = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let env = init_mock_stream_file(vmo, flags);

            let fio::FileInfo { stream: Some(stream), .. } = env.proxy.describe().await.unwrap()
            else {
                panic!("Missing stream")
            };
            let contents =
                stream.read_to_vec(zx::StreamReadOptions::empty(), 20).expect("read failed");
            assert_eq!(contents, VMO_CONTENTS);
        }

        #[fuchsia::test]
        async fn test_stream_read() {
            let vmo_contents = [9, 8, 7, 6, 5, 4, 3, 2, 1, 0];
            let vmo = zx::Vmo::create(vmo_contents.len() as u64).unwrap();
            vmo.write(&vmo_contents, 0).unwrap();
            let flags = fio::PERM_READABLE;
            let env = init_mock_stream_file(vmo, flags);

            let data = env
                .proxy
                .read(vmo_contents.len() as u64)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            assert_eq!(data, vmo_contents);

            let events = env.file.operations.lock();
            assert_eq!(
                *events,
                [FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },]
            );
        }

        #[fuchsia::test]
        async fn test_stream_read_at() {
            let vmo_contents = [9, 8, 7, 6, 5, 4, 3, 2, 1, 0];
            let vmo = zx::Vmo::create(vmo_contents.len() as u64).unwrap();
            vmo.write(&vmo_contents, 0).unwrap();
            let flags = fio::PERM_READABLE;
            let env = init_mock_stream_file(vmo, flags);

            const OFFSET: u64 = 4;
            let data = env
                .proxy
                .read_at((vmo_contents.len() as u64) - OFFSET, OFFSET)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            assert_eq!(data, vmo_contents[OFFSET as usize..]);

            let events = env.file.operations.lock();
            assert_eq!(
                *events,
                [FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_R, is_append: false, is_linkable: true }
                },]
            );
        }

        #[fuchsia::test]
        async fn test_stream_write() {
            const DATA_SIZE: u64 = 10;
            let vmo = zx::Vmo::create(DATA_SIZE).unwrap();
            let flags = fio::PERM_WRITABLE;
            let env = init_mock_stream_file(
                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                flags,
            );

            let data: [u8; DATA_SIZE as usize] = [9, 8, 7, 6, 5, 4, 3, 2, 1, 0];
            let written =
                env.proxy.write(&data).await.unwrap().map_err(Status::err_from_raw).unwrap();
            assert_eq!(written, DATA_SIZE);
            let mut vmo_contents = [0; DATA_SIZE as usize];
            vmo.read(&mut vmo_contents, 0).unwrap();
            assert_eq!(vmo_contents, data);

            let events = env.file.operations.lock();
            assert_eq!(
                *events,
                [FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_W, is_append: false, is_linkable: true }
                },]
            );
        }

        #[fuchsia::test]
        async fn test_stream_write_at() {
            const OFFSET: u64 = 4;
            const DATA_SIZE: u64 = 10;
            let vmo = zx::Vmo::create(DATA_SIZE + OFFSET).unwrap();
            let flags = fio::PERM_WRITABLE;
            let env = init_mock_stream_file(
                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                flags,
            );

            let data: [u8; DATA_SIZE as usize] = [9, 8, 7, 6, 5, 4, 3, 2, 1, 0];
            let written = env
                .proxy
                .write_at(&data, OFFSET)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            assert_eq!(written, DATA_SIZE);
            let mut vmo_contents = [0; DATA_SIZE as usize];
            vmo.read(&mut vmo_contents, OFFSET).unwrap();
            assert_eq!(vmo_contents, data);

            let events = env.file.operations.lock();
            assert_eq!(
                *events,
                [FileOperation::Init {
                    options: FileOptions { rights: RIGHTS_W, is_append: false, is_linkable: true }
                }]
            );
        }

        #[fuchsia::test]
        async fn test_stream_seek() {
            let vmo_contents = [9, 8, 7, 6, 5, 4, 3, 2, 1, 0];
            let vmo = zx::Vmo::create(vmo_contents.len() as u64).unwrap();
            vmo.write(&vmo_contents, 0).unwrap();
            let flags = fio::PERM_READABLE;
            let env = init_mock_stream_file(vmo, flags);

            let position = env
                .proxy
                .seek(fio::SeekOrigin::Start, 8)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            assert_eq!(position, 8);
            let data = env.proxy.read(2).await.unwrap().map_err(Status::err_from_raw).unwrap();
            assert_eq!(data, [1, 0]);

            let position = env
                .proxy
                .seek(fio::SeekOrigin::Current, -4)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            // Seeked to 8, read 2, seeked backwards 4. 8 + 2 - 4 = 6.
            assert_eq!(position, 6);
            let data = env.proxy.read(2).await.unwrap().map_err(Status::err_from_raw).unwrap();
            assert_eq!(data, [3, 2]);

            let position = env
                .proxy
                .seek(fio::SeekOrigin::End, -6)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            assert_eq!(position, 4);
            let data = env.proxy.read(2).await.unwrap().map_err(Status::err_from_raw).unwrap();
            assert_eq!(data, [5, 4]);

            let e = env
                .proxy
                .seek(fio::SeekOrigin::Start, -1)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .expect_err("Seeking before the start of a file should be an error");
            assert_eq!(e, Status::INVALID_ARGS);
        }

        #[fuchsia::test]
        async fn test_stream_set_flags() {
            let data = [0, 1, 2, 3, 4];
            let vmo = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, 100).unwrap();
            let flags = fio::PERM_WRITABLE;
            let env = init_mock_stream_file(
                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                flags,
            );

            let written =
                env.proxy.write(&data).await.unwrap().map_err(Status::err_from_raw).unwrap();
            assert_eq!(written, data.len() as u64);
            // Data was not appended.
            assert_eq!(vmo.get_content_size().unwrap(), 100);

            // Switch to append mode.
            env.proxy
                .set_flags(fio::Flags::FILE_APPEND)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            env.proxy
                .seek(fio::SeekOrigin::Start, 0)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            let written =
                env.proxy.write(&data).await.unwrap().map_err(Status::err_from_raw).unwrap();
            assert_eq!(written, data.len() as u64);
            // Data was appended.
            assert_eq!(vmo.get_content_size().unwrap(), 105);

            // Switch out of append mode.
            env.proxy
                .set_flags(fio::Flags::empty())
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            env.proxy
                .seek(fio::SeekOrigin::Start, 0)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            let written =
                env.proxy.write(&data).await.unwrap().map_err(Status::err_from_raw).unwrap();
            assert_eq!(written, data.len() as u64);
            // Data was not appended.
            assert_eq!(vmo.get_content_size().unwrap(), 105);
        }

        #[fuchsia::test]
        async fn test_stream_read_validates_count() {
            let vmo = zx::Vmo::create(10).unwrap();
            let flags = fio::PERM_READABLE;
            let env = init_mock_stream_file(vmo, flags);
            let result = env
                .proxy
                .read(fio::MAX_TRANSFER_SIZE + 1)
                .await
                .unwrap()
                .map_err(Status::err_from_raw);
            assert_eq!(result, Err(Status::OUT_OF_RANGE));
        }

        #[fuchsia::test]
        async fn test_stream_read_at_validates_count() {
            let vmo = zx::Vmo::create(10).unwrap();
            let flags = fio::PERM_READABLE;
            let env = init_mock_stream_file(vmo, flags);
            let result = env
                .proxy
                .read_at(fio::MAX_TRANSFER_SIZE + 1, 0)
                .await
                .unwrap()
                .map_err(Status::err_from_raw);
            assert_eq!(result, Err(Status::OUT_OF_RANGE));
        }

        #[fuchsia::test]
        async fn test_stream_readonly_vmo_stream_options() {
            const VMO_CONTENTS: &[u8] = b"readonly";
            let vmo = zx::Vmo::create(VMO_CONTENTS.len() as u64).unwrap();
            vmo.write(VMO_CONTENTS, 0).unwrap();
            let rights = vmo.basic_info().unwrap().rights;
            let ro_vmo = vmo.replace_handle(rights - zx::Rights::WRITE).unwrap();

            let env = init_mock_stream_file(ro_vmo, fio::PERM_READABLE | fio::PERM_WRITABLE);
            let data = env
                .proxy
                .read(VMO_CONTENTS.len() as u64)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            assert_eq!(data, VMO_CONTENTS);
            let write_err = env.proxy.write(b"x").await.unwrap().map_err(Status::err_from_raw);
            assert_eq!(write_err, Err(Status::ACCESS_DENIED));

            // Toggling `FILE_APPEND` via `set_flags` must still deny writes because `MODE_WRITE`
            // was stripped when creating the stream.
            env.proxy
                .set_flags(fio::Flags::FILE_APPEND)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            let append_err = env.proxy.write(b"x").await.unwrap().map_err(Status::err_from_raw);
            assert_eq!(append_err, Err(Status::ACCESS_DENIED));

            // Cloning the connection must also use `GetVmo::stream_options`.
            let (cloned_proxy, cloned_server) =
                env.scope.domain().create_proxy::<fio::FileMarker>();
            env.proxy.clone(cloned_server.into_channel().into()).unwrap();
            let cloned_data = cloned_proxy
                .read(VMO_CONTENTS.len() as u64)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            assert_eq!(cloned_data, VMO_CONTENTS);
            let cloned_write_err =
                cloned_proxy.write(b"x").await.unwrap().map_err(Status::err_from_raw);
            assert_eq!(cloned_write_err, Err(Status::ACCESS_DENIED));
        }

        #[cfg(fuchsia_api_level_at_least = "HEAD")]
        #[fuchsia::test]
        async fn test_stream_enable_verity_without_read_write_rights() {
            let vmo = zx::Vmo::create(10).unwrap();
            let env = init_mock_stream_file(vmo, fio::Flags::PERM_UPDATE_ATTRIBUTES);
            env.proxy
                .enable_verity(&fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![]),
                    ..Default::default()
                })
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
        }

        #[cfg(fuchsia_api_level_at_least = "HEAD")]
        #[fuchsia::test]
        async fn test_stream_enable_verity_replaces_connection() {
            let vmo = zx::Vmo::create(10).unwrap();
            vmo.write(b"0123456789", 0).unwrap();

            let verity_vmo = zx::Vmo::create(10).unwrap();
            verity_vmo.write(b"ABCDEFGHIJ", 0).unwrap();
            let rights = verity_vmo.basic_info().unwrap().rights;
            let ro_verity_vmo = verity_vmo.replace_handle(rights - zx::Rights::WRITE).unwrap();
            let replacement =
                MockFile::new_with_vmo(Box::new(always_succeed_callback), ro_verity_vmo);

            let env = init_mock_stream_file(vmo, fio::PERM_READABLE | fio::PERM_WRITABLE);
            *env.file.replacement_on_verity.lock() = Some(replacement.clone());
            let weak_original = Arc::downgrade(&env.file);
            let proxy = env.proxy;
            let _scope = env.scope;
            drop(env.file);

            // Advance the seek position before enabling verity; the replacement connection must
            // preserve it.
            assert_eq!(
                proxy.read(4).await.unwrap().map_err(Status::err_from_raw).unwrap(),
                b"0123"
            );

            proxy
                .enable_verity(&fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![]),
                    ..Default::default()
                })
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();

            // The original `MockFile` must have been closed and dropped before `enable_verity`
            // returned, even though `proxy` is still open.
            assert!(weak_original.upgrade().is_none());

            // Subsequent stream reads on `proxy` must read from `replacement`'s VMO starting at
            // the preserved seek offset (4), and writes must be rejected on the read-only stream.
            assert_eq!(
                proxy.read(4).await.unwrap().map_err(Status::err_from_raw).unwrap(),
                b"EFGH"
            );
            assert_eq!(
                proxy.write(b"x").await.unwrap().map_err(Status::err_from_raw),
                Err(Status::ACCESS_DENIED)
            );

            // `Describe` must return a read-only stream backed by `replacement`'s VMO.
            let info = proxy.describe().await.unwrap();
            let client_stream = info.stream.expect("expected stream");
            assert_eq!(
                client_stream.read_at_to_vec(zx::StreamReadOptions::empty(), 0, 10).unwrap(),
                b"ABCDEFGHIJ"
            );
            assert_eq!(
                client_stream.write_at(zx::StreamWriteOptions::empty(), 0, b"x"),
                Err(Status::ACCESS_DENIED)
            );

            // FIDL requests and `Close` must be dispatched to `replacement`.
            let _ = proxy
                .get_attributes(fio::NodeAttributesQuery::ID)
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            proxy.close().await.unwrap().map_err(Status::err_from_raw).unwrap();
            assert_eq!(
                *replacement.operations.lock(),
                vec![
                    FileOperation::GetAttributes { query: fio::NodeAttributesQuery::ID },
                    FileOperation::Sync,
                    FileOperation::Close,
                ]
            );
        }

        #[cfg(fuchsia_api_level_at_least = "HEAD")]
        #[fuchsia::test]
        async fn test_stream_enable_verity_replacement_failure_replies_ok_and_closes() {
            let vmo = zx::Vmo::create(10).unwrap();
            vmo.write(b"0123456789", 0).unwrap();

            // Strip read/write rights from the replacement VMO so `zx::Stream::create` fails with
            // `ACCESS_DENIED` inside `ReplacementConnection`.
            let bad_vmo = zx::Vmo::create(10).unwrap();
            let rights = bad_vmo.basic_info().unwrap().rights;
            let no_rw_vmo =
                bad_vmo.replace_handle(rights - zx::Rights::READ - zx::Rights::WRITE).unwrap();
            let replacement = MockFile::new_with_vmo(Box::new(always_succeed_callback), no_rw_vmo);

            let env = init_mock_stream_file(vmo, fio::PERM_READABLE | fio::PERM_WRITABLE);
            *env.file.replacement_on_verity.lock() = Some(replacement.clone());
            let weak_original = Arc::downgrade(&env.file);
            let proxy = env.proxy;
            let _scope = env.scope;
            drop(env.file);

            // `enable_verity` succeeded on the node, so the RPC must still return `Ok(())`.
            proxy
                .enable_verity(&fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![]),
                    ..Default::default()
                })
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();

            // Both the original node and the failed replacement node must be closed.
            assert!(weak_original.upgrade().is_none());
            assert_eq!(*replacement.operations.lock(), vec![FileOperation::Close]);

            // The channel must be closed with the epitaph from `zx::Stream::create`.
            let err = proxy.describe().await.expect_err("channel should be closed with epitaph");
            assert_matches!(
                err,
                fidl::Error::ClientChannelClosed { epitaph, .. }
                    if epitaph == Status::ACCESS_DENIED
            );
        }
    }
}
