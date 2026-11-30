# Graft Core static library

`libgraft_core.a` for `aarch64-apple-ios` is downloaded here by the CI workflow
before building the app. It is produced by `cargo build --release --target
aarch64-apple-ios` in the `core/` crate and uploaded as the `graft-core-ios`
artifact. Do not commit the binary.
