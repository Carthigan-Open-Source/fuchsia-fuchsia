# Package Resolver Integration Test TUF Template

This directory is a snapshot of initial TUF metadata (expiring in 2100), used
to speed up the package resolver integration tests with a pre-built empty TUF
repository.

If the metadata needs to be regenerated, use `ffx repository create` or
`fuchsia_repo::repo_builder::RepoBuilder` with the checked-in `keys/`
directory.
