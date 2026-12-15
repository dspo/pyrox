[package]
name = "{{name}}"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib", "rlib"]

[[bin]]
name = "{{name}}"
path = "src/main.rs"
required-features = ["bin"]

[features]
default = ["bin"]
bin = ["pyo3/auto-initialize"]

[dependencies]
{{pyrox_core}}
pyrox-rt = { git = "https://github.com/dspo/pyrox", branch = "main", default-features = false }
pyo3 = { version = "0.30", default-features = false, features = ["serde"] }
thiserror = "2"
{{ident}}_sdk = { path = "crates/{{ident}}_sdk" }
