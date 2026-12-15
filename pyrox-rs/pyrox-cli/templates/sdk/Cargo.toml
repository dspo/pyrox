[package]
name = "{{ident}}_sdk"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
pyrox = { git = "https://github.com/dspo/pyrox", branch = "main" }
pyrox-rt = { git = "https://github.com/dspo/pyrox", branch = "main", default-features = false }
pyo3 = { version = "0.30", default-features = false, features = ["serde"] }
thiserror = "2"
