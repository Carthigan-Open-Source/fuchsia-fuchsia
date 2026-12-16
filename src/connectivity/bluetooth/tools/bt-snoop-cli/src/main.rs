// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context as _, Error, format_err};
use argh::FromArgs;
use byteorder::{BigEndian, WriteBytesExt};
use fidl_fuchsia_bluetooth_snoop::{
    DevicePackets, PacketFormat, PacketObserverMarker, PacketObserverRequest, SnoopMarker,
    SnoopPacket, SnoopStartRequest,
};
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use futures::TryStreamExt;
use log::{error, info, warn};
use simplelog::{Config, LevelFilter, WriteLogger};
use std::fs::File;
use std::path::Path;
use std::{fmt, io};

const PCAP_CMD: u8 = 0x01;
const PCAP_ACL_DATA: u8 = 0x02;
const PCAP_SCO_DATA: u8 = 0x03;
const PCAP_EVENT: u8 = 0x04;
const PCAP_ISO_DATA: u8 = 0x05;

enum Format {
    Pcap,
    Pretty,
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let format = match self {
            Format::Pcap => "pcap",
            Format::Pretty => "pretty",
        };
        write!(f, "{}", format)
    }
}

impl std::str::FromStr for Format {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "pcap" => Format::Pcap,
            "pretty" => Format::Pretty,
            _ => {
                info!("Unrecognized format. Using pcap");
                Format::Pcap
            }
        })
    }
}

// Format described in https://wiki.wireshark.org/Development/LibpcapFileFormat#Global_Header
pub fn pcap_header() -> Vec<u8> {
    let mut wtr = vec![];
    wtr.write_u32::<BigEndian>(0xa1b2c3d4).unwrap(); // Magic number
    wtr.write_u16::<BigEndian>(2).unwrap(); // Major Version
    wtr.write_u16::<BigEndian>(4).unwrap(); // Minor Version
    wtr.write_i32::<BigEndian>(0).unwrap(); // Timezone: GMT
    wtr.write_u32::<BigEndian>(0).unwrap(); // Sigfigs
    wtr.write_u32::<BigEndian>(65535).unwrap(); // Max packet length
    wtr.write_u32::<BigEndian>(201).unwrap(); // Protocol: BLUETOOTH_HCI_H4_WITH_PHDR
    wtr
}

fn format_to_byte(format: Option<PacketFormat>) -> u8 {
    let Some(format) = format else {
        warn!("Packet format missing, using ACL DATA");
        return PCAP_ACL_DATA;
    };
    match format {
        PacketFormat::Command => PCAP_CMD,
        PacketFormat::AclData => PCAP_ACL_DATA,
        PacketFormat::SynchronousData => PCAP_SCO_DATA,
        PacketFormat::Event => PCAP_EVENT,
        PacketFormat::IsoData => PCAP_ISO_DATA,
        _ => {
            warn!("Unrecognized packet format, using ACL DATA");
            PCAP_ACL_DATA
        }
    }
}

fn timestamp_to_secs_and_micros(timestamp: i64) -> (u32, u32) {
    let timestamp = fasync::MonotonicDuration::from_nanos(timestamp);
    (
        timestamp.into_seconds() as u32,
        (timestamp.into_micros() % fasync::MonotonicDuration::from_seconds(1).into_micros()) as u32,
    )
}

// Format described in
// https://wiki.wireshark.org/Development/LibpcapFileFormat#Record_.28Packet.29_Header
pub fn to_pcap_fmt(pkt: SnoopPacket) -> Vec<u8> {
    let mut wtr = vec![];
    let (seconds, microseconds) = timestamp_to_secs_and_micros(pkt.timestamp.unwrap());
    wtr.write_u32::<BigEndian>(seconds as u32).unwrap(); // timestamp seconds
    wtr.write_u32::<BigEndian>(microseconds as u32).unwrap();
    // length is len(payload) + 4 octets for is_received + 1 octet for packet type
    wtr.write_u32::<BigEndian>((pkt.data.as_ref().unwrap().len() + 5) as u32).unwrap(); // number of octets of packet saved
    wtr.write_u32::<BigEndian>((pkt.length.unwrap() + 5) as u32).unwrap(); // actual length of packet
    let is_received = if pkt.is_received.unwrap() { 1 } else { 0 };
    wtr.write_u32::<BigEndian>(is_received).unwrap();
    wtr.write_u8(format_to_byte(pkt.format)).unwrap();
    wtr.extend(&pkt.data.unwrap());
    wtr
}

// Pretty print packet metadata with hex representation of payload
fn to_pretty_fmt(pkt: SnoopPacket) -> String {
    let payload = pkt
        .data
        .unwrap()
        .iter()
        .map(|byte| format!("{:x}", byte))
        .collect::<Vec<String>>()
        .join("");
    let (seconds, microseconds) = timestamp_to_secs_and_micros(pkt.timestamp.unwrap());
    let rx_or_tx = if pkt.is_received.unwrap() { "RX" } else { "TX" };
    let dbg_format = format!("{:?}", pkt.format.unwrap());
    format!("{seconds}.{microseconds:06}: {dbg_format:5} {rx_or_tx} {payload}\n")
}

/// Define the command line arguments that the tool accepts.
#[derive(FromArgs)]
#[argh(description = "Snoop Bluetooth controller packets")]
struct Opt {
    #[argh(switch, short = 'd')]
    /// dump the available history of snoop packets
    dump: bool,

    #[argh(option, short = 'f', default = "Format::Pcap")]
    /// file format. options: [pcap, pretty]. Defaults to `pcap`.
    format: Format,

    #[argh(option, short = 'c')]
    /// exit after N packets have been recorded
    count: Option<u64>,

    #[argh(option)]
    /// request snoop log for a single device by name.
    device: Option<String>,

    #[argh(option, short = 'o')]
    /// output location. Default: stdout
    output: Option<String>,

    #[argh(option, short = 't')]
    /// truncate packets to N bytes before outputting them
    truncate: Option<usize>,
}

/// Construct and print a human friendly message relaying the behavior the tool has been invoked
/// to use.
fn print_opts(opts: &Opt) {
    let action = if opts.dump { "Dumping" } else { "Following" };
    let device = if let Some(ref device) = opts.device { device } else { "all devices" };
    let truncate = if let Some(size) = opts.truncate {
        format!("Truncating packets to {} bytes. ", size)
    } else {
        String::new()
    };
    let count =
        if opts.count.is_some() { format!("up to {} ", opts.count.unwrap()) } else { "".into() };
    let output = opts.output.clone().unwrap_or_else(|| "stdout".to_string());
    info!("{action} snoop log for \"{device}\". {truncate}Outputting {count}packets to {output}.",);
}

fn write_header(out: &mut impl io::Write, format: &Format) -> io::Result<()> {
    match format {
        Format::Pcap => out.write_all(pcap_header().as_slice())?,
        Format::Pretty => {}
    }
    out.flush()
}

fn write_packet(out: &mut impl io::Write, format: &Format, packet: SnoopPacket) -> io::Result<()> {
    match format {
        Format::Pcap => out.write_all(to_pcap_fmt(packet).as_slice())?,
        Format::Pretty => out.write_all(to_pretty_fmt(packet).as_bytes())?,
    }
    out.flush()
}

fn main_res() -> Result<(), Error> {
    // Parse and transform command line arguments.
    let opts: Opt = argh::from_env();

    print_opts(&opts);

    let Opt { dump, format, truncate, count, device, output } = opts;

    let follow = !dump;

    let mut out = match output {
        Some(ref s) => {
            let path = Path::new(s);
            Box::new(File::create(&path).unwrap()) as Box<dyn io::Write>
        }
        None => Box::new(io::stdout()) as Box<dyn io::Write>,
    };

    // create and run the main future
    let main_future = async {
        let snoop_svc = connect_to_protocol::<SnoopMarker>()
            .context("failed to connect to bluetooth snoop interface")?;
        write_header(&mut out, &format)?;

        // Send request to start receiving snoop packets
        let (client, mut request_stream) =
            fidl::endpoints::create_request_stream::<PacketObserverMarker>();

        snoop_svc.start(SnoopStartRequest {
            follow: Some(follow),
            host_device: device,
            client: Some(client),
            ..Default::default()
        })?;

        // Receive snoop packet events and output them in the requested format.
        let mut pkt_count = 0;
        while let Some(request) = request_stream.try_next().await.expect("failed to fetch event") {
            if let PacketObserverRequest::Error { payload, .. } = request {
                return Err(format_err!("Error in packet stream: {payload:?}"));
            }
            let PacketObserverRequest::Observe {
                payload: DevicePackets { packets, .. },
                responder,
            } = request
            else {
                warn!("Unrecognized request from PacketObserver: {request:?}");
                continue;
            };
            let Some(packets) = packets else {
                warn!("No packets in Observe?");
                let _ = responder.send();
                continue;
            };
            for mut packet in packets {
                if let Some(size) = truncate {
                    packet.data.as_mut().unwrap().truncate(size);
                }
                write_packet(&mut out, &format, packet)?;
                if let Some(count) = count {
                    pkt_count += 1;
                    if pkt_count == count {
                        break;
                    }
                }
            }
            let _ = responder.send();
        }
        Ok(())
    };

    fasync::LocalExecutorBuilder::new().build().run_singlethreaded(main_future)
}

fn main() {
    let _ = WriteLogger::init(LevelFilter::Info, Config::default(), io::stderr()).unwrap();
    if let Err(e) = main_res() {
        error!("Error: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use byteorder::ReadBytesExt;

    struct ShortWriter {
        max_chunk: usize,
        interrupt_once: bool,
        buf: Vec<u8>,
    }

    impl ShortWriter {
        fn new(max_chunk: usize, interrupt_once: bool) -> Self {
            Self { max_chunk, interrupt_once, buf: Vec::new() }
        }
    }

    impl io::Write for ShortWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.interrupt_once {
                self.interrupt_once = false;
                return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
            }
            let n = data.len().min(self.max_chunk);
            self.buf.extend_from_slice(&data[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn make_packet(
        timestamp_nanos: i64,
        is_received: bool,
        format: PacketFormat,
        data: Vec<u8>,
    ) -> SnoopPacket {
        SnoopPacket {
            is_received: Some(is_received),
            format: Some(format),
            timestamp: Some(timestamp_nanos),
            length: Some(data.len() as u32),
            data: Some(data),
            ..Default::default()
        }
    }

    #[test]
    fn write_pcap_line_writer_preserves_bytes_after_newline() {
        // Stdout wraps LineWriter::with_capacity(1024, ...); a single `write()` call drops
        // trailing bytes after the last 0x0a when that tail is >= 1024 bytes.
        let mut payload1 = vec![0x01, b'\n'];
        payload1.extend((0..1024).map(|i| {
            let b = (i % 251) as u8;
            if b == b'\n' { 0x0b } else { b }
        }));
        assert!(!payload1[2..].contains(&b'\n'));
        assert!(payload1[2..].len() >= 1024);

        let payload2 = vec![0x11, 0x22, 0x33, 0x44];
        let pkt1 = make_packet(1_000_000_000, true, PacketFormat::AclData, payload1.clone());
        let pkt2 = make_packet(2_000_000_000, false, PacketFormat::Event, payload2.clone());

        let mut writer = io::LineWriter::with_capacity(1024, Vec::new());
        write_header(&mut writer, &Format::Pcap).expect("write pcap header");
        assert_eq!(writer.get_ref().as_slice(), pcap_header().as_slice());
        write_packet(&mut writer, &Format::Pcap, pkt1.clone()).expect("write first packet");
        write_packet(&mut writer, &Format::Pcap, pkt2.clone()).expect("write second packet");

        let written = writer.get_ref().as_slice();

        let mut expected = pcap_header();
        expected.extend(to_pcap_fmt(pkt1));
        expected.extend(to_pcap_fmt(pkt2));
        assert_eq!(written, expected.as_slice());

        // Verify PCAP record framing for both records following the 24-byte global header.
        let header = pcap_header();
        assert_eq!(&written[..header.len()], header.as_slice());
        let mut cursor = io::Cursor::new(&written[header.len()..]);
        for expected_payload in [&payload1, &payload2] {
            let _ts_sec = cursor.read_u32::<BigEndian>().expect("read ts_sec");
            let _ts_usec = cursor.read_u32::<BigEndian>().expect("read ts_usec");
            let incl_len = cursor.read_u32::<BigEndian>().expect("read incl_len") as usize;
            let orig_len = cursor.read_u32::<BigEndian>().expect("read orig_len") as usize;
            assert_eq!(incl_len, expected_payload.len() + 5);
            assert_eq!(orig_len, expected_payload.len() + 5);
            cursor.set_position(cursor.position() + incl_len as u64);
        }
        assert_eq!(cursor.position() as usize, written.len() - header.len());
    }

    #[test]
    fn write_pcap_handles_short_writes_and_interrupts() {
        let pkt1 = make_packet(
            1_000_002_000,
            true,
            PacketFormat::AclData,
            vec![0x01, b'\n', 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09],
        );
        let pkt2 = make_packet(2_000_005_000, false, PacketFormat::Command, vec![0xaa, 0xbb, 0xcc]);

        let mut writer = ShortWriter::new(7, true);
        write_header(&mut writer, &Format::Pcap).expect("write pcap header");
        writer.interrupt_once = true;
        write_packet(&mut writer, &Format::Pcap, pkt1.clone()).expect("write first packet");
        writer.interrupt_once = true;
        write_packet(&mut writer, &Format::Pcap, pkt2.clone()).expect("write second packet");

        let mut expected = pcap_header();
        expected.extend(to_pcap_fmt(pkt1));
        expected.extend(to_pcap_fmt(pkt2));
        assert_eq!(writer.buf, expected);
    }

    #[test]
    fn write_pretty_handles_short_writes_and_interrupts() {
        let pkt = make_packet(1_000_002_000, true, PacketFormat::Event, vec![0xa1, 0xb2, 0xc3]);

        let mut writer = ShortWriter::new(7, true);
        write_header(&mut writer, &Format::Pretty).expect("write pretty header");
        write_packet(&mut writer, &Format::Pretty, pkt.clone()).expect("write pretty packet");

        assert_eq!(writer.buf, to_pretty_fmt(pkt).into_bytes());
    }
}
