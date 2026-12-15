//! `#[derive(PyTypedDict)]` 的实现细节：类型映射与 `_types.pyi` 的生成。宏入口在 lib.rs。
//!
//! 用于 Rust → Python 的数据传递：SDK 方法的返回值、回调的数据结构。数据由 Rust 构造，
//! 结构由 Rust 的类型系统保证，Python 侧不需要运行时验证——TypedDict 零开销，就是 dict。
//!
//! ```ignore
//! #[derive(PyTypedDict)]
//! struct Goods {
//!     /// 商品名称。
//!     name: String,
//!     price: f64,
//!     tags: Vec<String>,
//!     /// 可选的描述。
//!     description: Option<String>,
//! }
//! ```
//!
//! 生成两样东西：
//! - `python/<module>/_types.pyi` 中的 TypedDict 声明（随 wheel 安装，IDE 据此补全与检查）；
//! - `IntoPyValue` 实现：经 `serde_json::to_value` 转换，所以结构体还需要 `Serialize`。
//!
//! 类型映射：`String→str`、`bool→bool`、整数→`int`、浮点→`float`、`Option<T>→T | None`、
//! `Vec<T>→list[T]`、`HashMap<String, T>→dict[str, T]`、`serde_json::Value→Any`，
//! 嵌套的其他 `PyTypedDict` 结构体按名字引用。泛型结构体用 PEP 695 语法（Python 3.14+）。

use syn::{GenericArgument, PathArguments, Type};

/// `#[derive(PyTypedDict)]` 的实现：生成 `_types.pyi` 中的 TypedDict 与 `IntoPyValue`。
pub(crate) fn expand(input: syn::DeriveInput) -> proc_macro2::TokenStream {
    let name = &input.ident;
    let syn::Data::Struct(data) = &input.data else {
        return syn::Error::new_spanned(name, "PyTypedDict 只支持结构体").to_compile_error();
    };
    let generics = &input.generics;
    let type_params: Vec<&syn::Ident> = generics.type_params().map(|p| &p.ident).collect();
    let generic_decl = if type_params.is_empty() { String::new() } else { format!("[{}]", type_params.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")) };

    let mut fields_src = String::new();
    for f in data.fields.iter() {
        let fname = f.ident.as_ref().map(|i| i.to_string()).unwrap_or_default();
        let ftype = py_type(&f.ty);
        let decl = if is_option(&f.ty) { format!("    {}: NotRequired[{}]", fname, ftype) } else { format!("    {}: {}", fname, ftype) };
        // 文档注释放在字段上方（Python 惯例）
        if let Some(d) = doc_comment(f) {
            fields_src.push_str(&format!("    \"\"\"{}\"\"\"\n", d.replace('"', "'")));
        }
        fields_src.push_str(&format!("{}\n", decl));
    }

    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR 未设置");
    let module = module_name(&manifest);
    let dir = python_source(&manifest).join(&module);
    std::fs::create_dir_all(&dir).expect("创建 python/<module>/ 失败");
    let path = dir.join("_types.pyi");
    let raw = std::fs::read_to_string(&path).unwrap_or_default();
    // 剥掉旧的文件头（每次重新生成只写一次）与同名类型的旧块。
    // 剥掉旧的文件头与 __all__：它们每次重新生成。
    let existing: String = raw.lines().filter(|l| !l.starts_with("from typing import") && !l.starts_with("__all__ = ")).map(|l| format!("{l}\n")).collect();
    // 压缩连续空行：块末尾与上一轮残留的空行会随每次生成累积。
    let existing = remove_block(&existing, &name.to_string());
    let existing = collapse_blank_lines(&existing);
    let block = format!(
        "class {}{}(TypedDict):\n    \"\"\"由 PyTypedDict 宏生成，对应 Rust 的 `{}`。\"\"\"\n{}",
        name, generic_decl, name, fields_src
    );
    // 文件头每次写入一次；existing 已剥掉旧的文件头。
    // __all__ 列出所有生成的类型，让 `from ._types import *` 在存根中可用。
    let mut names: Vec<String> = existing.lines().filter(|l| l.starts_with("class ")).
        filter_map(|l| l.trim_start_matches("class ").split(|c| c == '(' || c == '[').next().map(str::to_string)).collect();
    names.push(name.to_string());
    names.sort(); names.dedup();
    let mut content = String::from("from typing import Any, NotRequired, TypedDict\n\n");
    content.push_str(&format!("__all__ = [{}]\n\n", names.iter().map(|n| format!("\"{}\"", n)).collect::<Vec<_>>().join(", ")));
    content.push_str(&existing);
    content.push_str(&block);
    content.push('\n');
    std::fs::write(&path, content).expect("写入 _types.pyi 失败");

    // 泛型参数需要 Serialize（经 serde_json 中转）与 Send（IntoPyValue 的要求）。
    let mut generics = generics.clone();
    for p in generics.type_params_mut() {
        p.bounds.push(syn::parse_quote!(serde::Serialize));
        p.bounds.push(syn::parse_quote!(Send));
        p.bounds.push(syn::parse_quote!(Sync));
        p.bounds.push(syn::parse_quote!('static));
    }
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    quote::quote! {
        impl #impl_generics pyrox_rt::sdk::IntoPyValue for #name #ty_generics #where_clause {
            fn into_py<'py>(self, py: pyo3::Python<'py>) -> pyo3::PyResult<pyo3::Bound<'py, pyo3::PyAny>> {
                let value = serde_json::to_value(&self).map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
                pyrox_rt::pyjson::json_to_py(py, &value)
            }
        }
    }
}

/// Python 模块名：crate 源码中 `#[pyrox::sdk(name = "<module>")]` 的名字。
///
/// 这是权威来源——`#[pyrox::sdk]` 据此生成包装类，`#[derive(PyTypedDict)]` 据此放置存根，
/// `pyrox develop` 据此决定 `.so` 的位置。crate 名可以不同（例如 crate 叫 `meituan`、模块叫
/// `pyrox_meituan`）。找不到时退回 crate 目录名。
pub(crate) fn module_name(manifest: &str) -> String {
    let src = std::path::Path::new(manifest).join("src");
    let mut stack = vec![src];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().map(|e| e != "rs").unwrap_or(true) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let Some(pos) = text.find("pyrox::sdk") else { continue };
            let rest = &text[pos..];
            let Some(name_pos) = rest.find("name") else { continue };
            let after = &rest[name_pos..];
            let Some(q1) = after.find('"') else { continue };
            if let Some(q2) = after[q1 + 1..].find('"') {
                return after[q1 + 1..q1 + 1 + q2].to_string();
            }
        }
    }
    std::path::Path::new(manifest).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "sdk".into())
}

/// Python 包的生成目录：``<项目根>/python/src/<module>/``。
///
/// 项目级 ``python/`` 下只有一个 ``pyproject.toml``（由 ``pyrox init`` 生成），``src/`` 下每个
/// SDK 一个目录，与 ``app/``（业务代码）、``crates/``（Rust）三者职责清晰。``.py`` / ``.pyi``
/// 由宏写入，``.so`` 由 ``pyrox develop`` 放到同一位置，整个 ``src/`` 是生成物，加入 ``.gitignore``。
///
/// 项目根的判定：从 ``CARGO_MANIFEST_DIR`` 向上，最上层含 ``Cargo.toml`` 的目录。中间层
/// （如 ``crates/``）可能没有 ``Cargo.toml``，不能在它处停下。可用 SDK 的 ``Cargo.toml`` 中
/// ``[package.metadata.pyrox] python-source = "..."`` 覆盖（相对于 SDK 目录）。
pub(crate) fn python_source(manifest: &str) -> std::path::PathBuf {
    let sdk_dir = std::path::Path::new(manifest);
    if let Ok(text) = std::fs::read_to_string(sdk_dir.join("Cargo.toml")) {
        let mut in_section = false;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_section = line == "[package.metadata.pyrox]";
                continue;
            }
            if in_section {
                if let Some((k, v)) = line.split_once('=') {
                    if k.trim() == "python-source" {
                        return sdk_dir.join(v.trim().trim_matches('"'));
                    }
                }
            }
        }
    }
    let mut root = sdk_dir;
    let mut dir = sdk_dir;
    while let Some(parent) = dir.parent() {
        if parent.join("Cargo.toml").exists() {
            root = parent;
        }
        dir = parent;
    }
    root.join("python").join("src")
}

/// 删除 _types.pyi 中同名的旧块，避免重复生成。
/// 把连续的空行压缩为一个，并去掉开头与结尾的空行。
pub(crate) fn collapse_blank_lines(src: &str) -> String {
    let mut out = String::new();
    let mut blank = false;
    for line in src.lines() {
        if line.trim().is_empty() {
            if !out.is_empty() {
                blank = true;
            }
            continue;
        }
        if blank {
            out.push('\n');
            blank = false;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub(crate) fn remove_block(src: &str, name: &str) -> String {
    let marker = format!("class {}(", name).to_string();
    let marker_generic = format!("class {}[", name);
    let mut out = String::new();
    let mut skipping = false;
    for line in src.lines() {
        if line.starts_with(&marker) || line.starts_with(&marker_generic) {
            skipping = true;
            continue;
        }
        if skipping {
            // 块结束：遇到空行后的顶层语句（不以空格开头）
            if !line.trim().is_empty() && !line.starts_with(' ') {
                skipping = false;
            } else if line.trim().is_empty() {
                continue;
            } else {
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub(crate) fn doc_comment(field: &syn::Field) -> Option<String> {
    field.attrs.iter().filter(|a| a.path().is_ident("doc")).map(|a| {
        if let syn::Meta::NameValue(nv) = &a.meta {
            if let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) = &nv.value {
                return s.value().trim().to_string();
            }
        }
        String::new()
    }).find(|s| !s.is_empty())
}

pub(crate) fn is_option(ty: &Type) -> bool {
    if let Type::Path(p) = ty {
        if let Some(last) = p.path.segments.last() {
            return last.ident == "Option";
        }
    }
    false
}

pub(crate) fn inner_type<'a>(ty: &'a Type) -> Option<&'a Type> {
    if let Type::Path(p) = ty {
        if let Some(last) = p.path.segments.last() {
            if let PathArguments::AngleBracketed(args) = &last.arguments {
                return args.args.iter().find_map(|a| match a {
                    GenericArgument::Type(t) => Some(t),
                    _ => None,
                });
            }
        }
    }
    None
}

/// Rust 类型 → Python 类型注解。
pub(crate) fn py_type(ty: &Type) -> String {
    if let Type::Path(p) = ty {
        let segs: Vec<String> = p.path.segments.iter().map(|s| s.ident.to_string()).collect();
        let full = segs.join("::");
        let simple = segs.last().cloned().unwrap_or_default();
        // 基础类型
        match simple.as_str() {
            "String" | "str" => return "str".into(),
            "bool" => return "bool".into(),
            "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize" => return "int".into(),
            "f32" | "f64" => return "float".into(),
            _ => {}
        }
        // 标准库全路径
        if full == "std::string::String" { return "str".into(); }
        // Option<T> → T | None
        if simple == "Option" {
            let inner = inner_type(ty).map(py_type).unwrap_or_else(|| "Any".into());
            return format!("{inner} | None");
        }
        // Vec<T> → list[T]
        if simple == "Vec" {
            let inner = inner_type(ty).map(py_type).unwrap_or_else(|| "Any".into());
            return format!("list[{inner}]");
        }
        // HashMap<String, T> / BTreeMap<String, T> → dict[str, T]
        if (simple == "HashMap" || simple == "BTreeMap") && p.path.segments.len() >= 2 {
            let args = p.path.segments.last().unwrap().arguments.clone();
            if let PathArguments::AngleBracketed(a) = args {
                let types: Vec<&Type> = a.args.iter().filter_map(|x| match x { GenericArgument::Type(t) => Some(t), _ => None }).collect();
                if types.len() == 2 {
                    return format!("dict[{}, {}]", py_type(types[0]), py_type(types[1]));
                }
            }
        }
        if simple == "Value" && (full.contains("serde_json") || segs.len() == 1) {
            return "Any".into();
        }
        if simple == "DateTime" { return "str".into(); }
        // BTreeMap<K, V> / HashMap<K, V> → dict[K, V]
        if (simple == "BTreeMap" || simple == "HashMap") && inner_type(ty).is_some() {
            if let PathArguments::AngleBracketed(args) = &p.path.segments.last().unwrap().arguments {
                let types: Vec<String> = args.args.iter().filter_map(|a| match a { GenericArgument::Type(t) => Some(py_type(t)), _ => None }).collect();
                if types.len() == 2 {
                    return format!("dict[{}, {}]", types[0], types[1]);
                }
            }
        }
        // 带泛型参数的类型：Foo<T> → Foo[T]，保留参数的映射
        if let PathArguments::AngleBracketed(args) = &p.path.segments.last().unwrap().arguments {
            if simple == "PyResult" {
                return inner_type(ty).map(|t| py_type(t)).unwrap_or_else(|| "Any".to_string());
            }
            let types: Vec<String> = args.args.iter().filter_map(|a| match a {
                GenericArgument::Type(t) => Some(py_type(t)),
                _ => None,
            }).collect();
            if !types.is_empty() {
                return format!("{}[{}]", simple, types.join(", "));
            }
        }
        // 其他类型按名字引用：嵌套的 PyTypedDict / Pydantic 结构体，或泛型参数 T
        return match simple.as_str() {
            "BTreeMap" | "HashMap" => "dict[str, Any]".to_string(),
            _ => simple,
        };
    }
    "Any".to_string()
}

#[cfg(test)]
mod blank_line_tests {
    use super::collapse_blank_lines;

    #[test]
    fn collapses_runs_and_trims_ends() {
        assert_eq!(collapse_blank_lines("\n\n\na\n\n\n\nb\n\n"), "a\n\nb\n");
    }
}
