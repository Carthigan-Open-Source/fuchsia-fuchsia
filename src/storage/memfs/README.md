# memfs: a simple in-memory filesystem

This library implements a simple in-memory filesystem for Fuchsia.

It currently has no settings. Because file data is backed by unbounded VMOs (and
metadata uses heap allocation), it can expand to fill all available memory and
the max size values from POSIX `statvfs()` and FIDL
`fuchsia.io.Node.QueryFilesystem()` may not have much meaning.
