# Software delivery

<<../../_common/intro/_packages_intro.md>>

<<../../_common/intro/_packages_serving.md>>

<<../../_common/intro/_packages_storing.md>>

## Exercise: Packages

So far in this codelab, you've been experiencing on demand software delivery
to your device and you probably didn't even know it! In this exercise, you'll
peel back the covers and see the details of how packages are delivered and stored
on a Fuchsia device.

<<../_common/_restart_femu.md>>

### Start a local package server

Run the following command to start a package server and enable the emulator to
load software packages:

```posix-terminal
fx serve
```

The command prints output similar to the following, indicating the server is
running and has successfully registered the emulator as a target device:

```none {:.devsite-disable-click-to-copy}
[serve] Discovery...
[serve] Device up
[serve] Registering devhost as update source
[serve] Ready to push packages!
[serve] Target uptime: 139
[pm auto] adding client: [fe80::5888:cea3:7557:7384%qemu]:46126
[pm auto] client count: 1
```

### Examine the package server

The `fx serve` command runs a **local package server** used to deliver
packages to the target devices. By default, this server runs at on port 8083.

Open a browser to `http://localhost:8083`. This loads an HTML page listing all
the packages currently available in the package repository. Each one of these
are packages that can be delivered to the device.

### Monitor package loading

Packages are resolved and loaded on demand by a Fuchsia device. Take a look at
this in action with the `sed` package.

Resolve the package on the target device:

```posix-terminal
ffx target package resolve fuchsia-pkg://fuchsia.com/sed
```

```none {:.devsite-disable-click-to-copy}
Successfully resolved fuchsia-pkg://fuchsia.com/sed
```

Inspect recent package resolves recorded by `pkg-cache` to verify that the
package was loaded from your local TUF repository:

```posix-terminal
ffx inspect show bootstrap/pkg-cache:root/fuchsia.pkg.PackageResolver-full/recent | grep -B 7 'fuchsia-pkg://fuchsia.com/sed'
```

The output shows the matching entry with `authority = tuf`:

```none {:.devsite-disable-click-to-copy}
          42:
            authority = tuf
            blob_source = Some(http://.../blobs/1)
            end_boot_ns = ...
            hash = 0c984164aa7ead991702a47423c042fd2b07159e3a36815b62d095781250aa6e
            result = success
            start_boot_ns = ...
            url = fuchsia-pkg://fuchsia.com/sed
```

Fuchsia resolved the package and loaded it from the local TUF repository on
demand!

### Explore package metadata

Now that you've seen how packages are resolved, you can explore the contents of
the `sed` package.

Use the `ffx target package explore` command to open an interactive shell with
the package loaded at `/pkg` (this re-resolves the package, so if the remote
repository has been updated since the previous `ffx target package resolve`, it
explores the updated package):

```posix-terminal
ffx target package explore fuchsia-pkg://fuchsia.com/sed
```

**Inside the explore shell**, list the top-level contents of the package:

<pre class="devsite-click-to-copy">
<span class="no-select">[explore shell] $ </span>ls /pkg
</pre>

```none {:.devsite-disable-click-to-copy}
d  0        0 bin
d  0        0 lib
-  0       64 meta
```

You can see `bin/` for executables, `lib/` for shared library dependencies, and
`meta` for package metadata.

**Inside the explore shell**, inspect the package metadata files in `/pkg/meta`:

<pre class="devsite-click-to-copy">
<span class="no-select">[explore shell] $ </span>cat /pkg/meta/package
</pre>

```none {:.devsite-disable-click-to-copy}
{"name":"sed","version":"0"}
```

<pre class="devsite-click-to-copy">
<span class="no-select">[explore shell] $ </span>cat /pkg/meta/contents
</pre>

```none {:.devsite-disable-click-to-copy}
bin/sed=...
lib/ld.so.1=...
lib/libc++.so.2=...
lib/libc++abi.so.1=...
lib/libfdio.so=...
lib/libunwind.so.1=...
```

This maps each content BLOB in the package to its content address (Merkle root).

**Inside the explore shell**, type `exit` to return to the shell on your
development machine:

<pre class="devsite-click-to-copy">
<span class="no-select">[explore shell] $ </span>exit
</pre>

## What's Next?

Congratulations! You now have a better understanding of what makes Fuchsia
unique and the goals driving this new platform's design.

In the next module, you'll learn more about the Fuchsia open source project and
the tools used to build and customize the system:

<a class="button button-primary"
    href="/docs/get-started/learn/build">Building Fuchsia</a>
