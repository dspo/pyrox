//! `sdk` 与 `class`：把一个纯 Rust 的 `impl` 块变成 PyO3 模块，开发者只写业务逻辑。
//!
//! 包名是 `pyrox`（目录名 pyrox-sdk）：SDK crate 依赖 `pyrox`，写宏时用 `#[pyrox::sdk]`，
//! 与 Python 侧的 `pyrox` 包同名，便于记忆。
//!
//! 开发者写：
//!
//! ```ignore
//! #[pyrox_class]
//! #[derive(Clone)]
//! struct Client { /* 凭据等字段 */ }
//!
//! #[pyrox::sdk(name = "pyrox_meituan")]
//! impl Client {
//!     fn new(apps: &Bound<'_, PyDict>) -> PyResult<Self> { ... }   // 构造函数，原样暴露
//!
//!     async fn list_goods(&self, shop: Shop, offset: u32, limit: u32) -> Result<Response> { ... }
//! }
//! ```
//!
//! 宏生成 `#[pyclass]`、`#[pymethods]` 与 `#[pymodule]`。每个 async 方法被包装成：
//! 提取参数 → 用 `pyrox_rt::future_into_py` 提交到引擎的事件循环 → 用 `IntoPyValue`
//! 把返回值转成 Python 对象。开发者不再接触 GIL、`'static` 约束和 JSON 转换。
//!
//! 返回值需要实现 `pyrox_rt::sdk::IntoPyValue`，错误需要 `Into<PyErr>`（`SdkError` 已实现）。
//! 同步方法（含 `new`）原样进入 `#[pymethods]`，可以自由使用 PyO3 的类型。

mod typed_dict;

use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, ImplItem, ItemImpl, Meta};

#[proc_macro_attribute]
pub fn class(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as syn::ItemStruct);
    quote! { #[pyo3::pyclass] #item }.into()
}

#[proc_macro_attribute]
pub fn sdk(attr: TokenStream, item: TokenStream) -> TokenStream {
    let module_name = parse_module_name(&attr);
    let item = parse_macro_input!(item as ItemImpl);
    let self_ty = &item.self_ty;

    let mut plain = Vec::new();
    let mut wrapped = Vec::new();
    let mut wrapped_src: Vec<syn::ImplItemFn> = Vec::new();
    let mut originals = Vec::new();
    for member in item.items.iter() {
        let ImplItem::Fn(m) = member else { continue };
        if m.sig.asyncness.is_some() {
            // 原始的 async 方法改名为 `<name>_impl`，放在一个普通的 impl 块里；
            // 包装后的同名方法放在 #[pymethods] 中，调用 _impl 版本。
            let mut inner = m.clone();
            inner.sig.ident = quote::format_ident!("{}_impl", m.sig.ident);
            inner.vis = syn::Visibility::Inherited;
            inner.attrs.retain(|a| !a.path().is_ident("pyo3") && !a.path().is_ident("py_type"));
            originals.push(inner);
            wrapped.push(wrap_async_method(m));
            wrapped_src.push(m.clone());
        } else {
            plain.push(m.clone());
        }
    }

    let plain_refs: Vec<_> = plain.iter().collect();
    let async_refs: Vec<_> = wrapped_src.iter().collect();
    let module_fn = quote::format_ident!("{}", module_name);
    let out = quote! {
        impl #self_ty {
            #(#originals)*
        }

        #[pyo3::pymethods]
        impl #self_ty {
            #(#plain)*
            #(#wrapped)*
        }

        #[pyo3::pymodule(name = "_native")]
        pub fn #module_fn(m: &pyo3::Bound<'_, pyo3::prelude::PyModule>) -> pyo3::PyResult<()> {
            m.add_class::<#self_ty>()?;
            Ok(())
        }

        /// 交给 `Engine::sdk` 的注册信息，开发者不需要接触注册函数。
        pub const SDK: pyrox_rt::SdkRegistration = pyrox_rt::SdkRegistration {
            module_name: #module_name,
            registrar: #module_fn,
        };
    };
    // 生成类型存根，供 IDE 识别 SDK 接口。
    emit_stub(&module_name, self_ty, &plain_refs, &async_refs);
    out.into()
}

fn parse_module_name(attr: &TokenStream) -> String {
    // 期望 `name = "xxx"`；解析失败时退回默认名，由编译器在别处报错。
    let tokens = attr.clone();
    let parsed: Result<Meta, _> = syn::parse(tokens.into());
    match parsed {
        Ok(Meta::NameValue(nv)) => match nv.value {
            syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) => s.value(),
            _ => "__pyrox_sdk".to_string(),
        },
        _ => "__pyrox_sdk".to_string(),
    }
}

/// 把 `async fn(&self, args...) -> Result<T, E>` 包装成 PyO3 能接受的同步函数。
///
/// 生成的函数体：把 `self` 与参数 move 进 async 块，调用原方法，然后由
/// `pyrox_rt::sdk::finish` 在 GIL 下把 `Result<T, E>` 转成 Python 对象。
/// 开发者只写业务逻辑，不接触 GIL、`'static` 约束和 JSON 转换。
fn wrap_async_method(m: &syn::ImplItemFn) -> proc_macro2::TokenStream {
    let vis = &m.vis;
    let ident = &m.sig.ident;
    let ident_impl = quote::format_ident!("{}_impl", ident);
    let inputs = &m.sig.inputs;
    let attrs: Vec<_> = m.attrs.iter().filter(|a| a.path().is_ident("pyo3")).collect();
    // PyO3 约定 &self 必须是第一个参数，py 紧随其后；其余参数原样排列。
    let mut iter = inputs.iter();
    let self_arg = iter.next();
    let typed_args: Vec<_> = iter.cloned().collect();
    let arg_idents: Vec<_> = typed_args.iter().filter_map(|a| match a {
        syn::FnArg::Typed(p) => match &*p.pat {
            syn::Pat::Ident(id) => Some(id.ident.clone()),
            _ => None,
        },
        _ => None,
    }).collect();

    quote! {
        #(#attrs)*
        #vis fn #ident<'py>(#self_arg, py: pyo3::Python<'py>, #(#typed_args),*) -> pyo3::PyResult<pyo3::Bound<'py, pyo3::PyAny>> {
            let this = self.clone();
            pyrox_rt::future_into_py(py, async move {
                let result = this.#ident_impl(#(#arg_idents),*).await;
                pyrox_rt::sdk::finish(result)
            })
        }
    }
}

/// 把 impl 块中的方法签名输出为 Python 类型存根（`.pyi`），写到 `OUT_DIR`。
///
/// 这是 `pyrox_sdk` 的第二职责：让 IDE 在不运行代码的情况下识别 SDK 的接口。
/// 存根由宏生成，与 Rust 签名不会漂移；开发者不手写。
/// `build.rs` 把 `OUT_DIR/<module>.pyi` 放到 wheel 能带上的位置。
fn emit_stub(module_name: &str, self_ty: &syn::Type, plain: &[&syn::ImplItemFn], async_fns: &[&syn::ImplItemFn]) {
    let class_name = type_name(self_ty);
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR 未设置");
    let dir = std::path::Path::new(&manifest).join("python").join(module_name);
    std::fs::create_dir_all(&dir).expect("创建 python/<module>/ 失败");

    // ---- 存根：精确的类型，供 IDE 与类型检查 ----
    let mut stub = String::new();
    stub.push_str(&format!("\"\"\"由 pyrox_sdk 宏生成，勿手改。对应 Rust 的 `{}`。\"\"\"\n\n", class_name));
    stub.push_str("from typing import Any\n\nfrom ._types import *\n\n");
    stub.push_str(&format!("class {}:\n", class_name));
    for m in plain.iter().copied() {
        if let Some(sig) = py_signature(m, false) {
            stub.push_str(&format!("    {}\n", sig));
        }
    }
    for m in async_fns.iter().copied() {
        if let Some(sig) = py_signature(m, true) {
            stub.push_str(&format!("    {}\n", sig));
        }
    }
    std::fs::write(dir.join("__init__.pyi"), stub).expect("写入 .pyi 失败");

    // _native 的存根：IDE 分析 from . import _native 时能知道 _native.Client 的类型。
    // 没有它，PyCharm 系 IDE 会把 _native.Client 当成 Unknown。
    let mut native = String::new();
    native.push_str("\"\"\"编译的扩展模块 _native 的类型存根，由 pyrox_sdk 宏生成。\"\"\"\n\n");
    native.push_str("from typing import Any\n\nfrom . import _types as _t\n\n\n");
    native.push_str(&format!("class {}:\n", class_name));
    for m in plain.iter().copied() {
        if let Some(sig) = py_signature_native(m, false) {
            native.push_str(&format!("    {}\n", sig));
        }
    }
    for m in async_fns.iter().copied() {
        if let Some(sig) = py_signature_native(m, true) {
            native.push_str(&format!("    {}\n", sig));
        }
    }
    std::fs::write(dir.join("_native.pyi"), native).expect("写入 _native.pyi 失败");

    // ---- 运行时包装：真实的 Python 类，方法体调用 .so 中的原生模块 ----
    // 这样 IDE 能跳转、补全、查看文档，而不是 Unknown；运行时只多一次属性查找。
    let mut py = String::new();
    py.push_str(&format!("\"\"\"由 pyrox_sdk 宏生成，勿手改。对应 Rust 的 `{}`。\"\"\"\n\n", class_name));
    py.push_str("from . import _native\n\n__all__ = [\"Client\"]\n\n\n");
    py.push_str(&format!("class {}:\n", class_name));
    py.push_str(&format!("    \"\"\"对应 Rust 的 `{}`。方法实现位于编译的扩展模块 _native 中。\"\"\"\n\n", class_name));
    // 方法签名写具体参数（与存根一致），IDE 不需要靠 .pyi 补充就能推断。
    py.push_str("    def __init__(self");
    for m in plain.iter().copied().filter(|m| m.sig.ident == "new") {
        py.push_str(&py_params_py(m));
    }
    py.push_str("):\n");
    py.push_str(&format!("        self._native = _native.{}(", class_name));
    py.push_str(&py_args_list(plain.iter().copied().find(|m| m.sig.ident == "new").map(|m| m.sig.inputs.iter().skip(1).cloned().collect()).unwrap_or_default()));
    py.push_str(")\n");
    for m in plain.iter().copied().chain(async_fns.iter().copied()) {
        let name = m.sig.ident.to_string();
        if name == "new" { continue; }
        let prefix = if m.sig.asyncness.is_some() { "async " } else { "" };
        py.push_str(&format!("\n    {}def {}(self", prefix, name));
        py.push_str(&py_params_py(m));
        py.push_str("):\n");
        py.push_str(&format!("        return {}self._native.{}(", if m.sig.asyncness.is_some() { "await " } else { "" }, name));
        py.push_str(&py_args_list(m.sig.inputs.iter().skip(1).cloned().collect()));
        py.push_str(")\n");
    }
    std::fs::write(dir.join("__init__.py"), py).expect("写入 .py 失败");
}

fn type_name(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()).unwrap_or_else(|| "Client".into()),
        _ => "Client".into(),
    }
}

/// 把一个方法签名转为 Python 存根中的一行。参数与返回值统一映射为 Any：
/// Rust 类型与 Python 类型的精确对应由 PyO3 的转换规则决定，Any 是准确的上界。
fn py_signature(m: &syn::ImplItemFn, is_async: bool) -> Option<String> {
    eprintln!("PYROX_DEBUG {} attrs={}", m.sig.ident, m.attrs.len());
    // 对 Python 可见的参数：跳过 self 与 PyO3 注入的 `py: Python`（它不出现在 Python 侧）。
    // 参数类型从 Rust 注解映射，让存根精确而不是全部 Any。
    let visible: Vec<String> = m.sig.inputs.iter().filter_map(|a| {
        if is_self(a) || is_py(a) {
            return None;
        }
        match a {
            // 参数上的 #[pyrox::py_type(expr = "...")] 可以覆盖 Python 侧的类型注解，
            // 用于 Rust 用 String 承载 JSON 这类没有直接对应的情况。
            syn::FnArg::Typed(p) => {
                let name = param_name(a);
                // 方法级属性 #[py_type(name = "...")] 按参数名覆盖 Python 侧的类型注解，
                // 用于 Rust 用 String 承载 JSON 这类没有直接对应的情况。
                let override_ty = m.attrs.iter().find_map(|attr| {
                    // #[py_type(name = "T", other = "U")]：括号内是逗号分隔的 name = "T"
                    let list = attr.parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated).ok()?;
                    list.into_iter().find_map(|meta| {
                        if let syn::Meta::NameValue(nv) = meta {
                            if nv.path.is_ident(&name) {
                                if let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(ref s), .. }) = nv.value { return Some(s.value()); }
                            }
                        }
                        None
                    })
                });
                let ty = override_ty.unwrap_or_else(|| typed_dict::py_type(&p.ty));
                Some(format!("{}: {}", name, ty))
            }
            _ => Some(param_name(a)),
        }
    }).collect();
    if m.sig.ident == "new" {
        // 可选参数（Option<T>）在 Python 侧有默认值 None。
        let visible: Vec<String> = m.sig.inputs.iter().filter(|a| !is_self(a) && !is_py(a)).map(|a| match a {
            syn::FnArg::Typed(p) => {
                let name = param_name(a);
                let ty = typed_dict::py_type(&p.ty);
                if typed_dict::is_option(&p.ty) { format!("{}: {} = ...", name, ty) } else { format!("{}: {}", name, ty) }
            }
            _ => param_name(a),
        }).collect();
        return Some(format!("def __init__({}) -> None: ...", [vec!["self".to_string()], visible].concat().join(", ")));
    }
    let name = m.sig.ident.to_string();
    let mut params = vec!["self".to_string()];
    params.extend(visible);
    let prefix = if is_async { "async def" } else { "def" };
    // 返回值：Result<T, E> 取 T；T 经 py_type 映射。
    let ret = match &m.sig.output {
        syn::ReturnType::Type(_, t) => typed_dict::py_type(result_ok_type(t).unwrap_or(t.as_ref())),
        syn::ReturnType::Default => "None".to_string(),
    };
    Some(format!("{} {}({}) -> {}: ...", prefix, name, params.join(", "), ret))
}

/// `Result<T, E>` 取出 T；不是 Result 时返回 None。
fn result_ok_type(ty: &syn::Type) -> Option<&syn::Type> {
    if let syn::Type::Path(p) = ty {
        if let Some(last) = p.path.segments.last() {
            if last.ident == "Result" {
                if let syn::PathArguments::AngleBracketed(args) = &last.arguments {
                    return args.args.iter().find_map(|a| match a {
                        syn::GenericArgument::Type(t) => Some(t),
                        _ => None,
                    });
                }
            }
        }
    }
    None
}

fn is_self(a: &syn::FnArg) -> bool {
    matches!(a, syn::FnArg::Receiver(_))
}

/// PyO3 的 `py: Python<'_>` 参数由 PyO3 注入，不是 Python 侧的参数。
fn is_py(a: &syn::FnArg) -> bool {
    match a {
        syn::FnArg::Typed(p) => match &*p.ty {
            syn::Type::Path(t) => t.path.segments.last().map(|s| s.ident == "Python").unwrap_or(false),
            _ => false,
        },
        _ => false,
    }
}

fn param_name(a: &syn::FnArg) -> String {
    match a {
        syn::FnArg::Typed(p) => match &*p.pat {
            syn::Pat::Ident(id) => id.ident.to_string(),
            _ => "_".to_string(),
        },
        syn::FnArg::Receiver(_) => "self".to_string(),
    }
}

/// 把 Rust 结构体变成 Python 侧的 TypedDict，并实现 `IntoPyValue`。
///
/// 用于 Rust → Python 的数据传递（SDK 返回值、回调结构）：数据由 Rust 构造，结构由
/// Rust 的类型保证，Python 侧不需要运行时验证。TypedDict 零开销，运行时就是 dict。
/// 存根写入 `python/<module>/_types.pyi`，随 wheel 安装；结构体还需要 `Serialize`。
///
/// ```ignore
/// #[derive(Serialize, PyTypedDict)]
/// struct Goods { name: String, price: f64, tags: Vec<String>, note: Option<String> }
/// ```
#[proc_macro_derive(PyTypedDict)]
pub fn py_typed_dict(input: TokenStream) -> TokenStream {
    typed_dict::expand(parse_macro_input!(input as syn::DeriveInput)).into()
}

/// 生成 Python 包装方法的参数列表（带类型注解，与存根一致）。
fn py_params_py(m: &syn::ImplItemFn) -> String {
    let mut out = String::new();
    for a in m.sig.inputs.iter().skip(1) {
        if is_self(a) || is_py(a) { continue; }
        let syn::FnArg::Typed(p) = a else { continue };
        let name = param_name(a);
        let ty = typed_dict::py_type(&p.ty);
        if typed_dict::is_option(&p.ty) {
            out.push_str(&format!(", {}: {} = None", name, ty));
        } else {
            out.push_str(&format!(", {}: {}", name, ty));
        }
    }
    out
}

/// 生成调用时的实参列表。
fn py_args_list(inputs: Vec<syn::FnArg>) -> String {
    let names: Vec<String> = inputs.iter().filter_map(|a| {
        if is_self(a) || is_py(a) { return None; }
        Some(param_name(a))
    }).collect();
    names.join(", ")
}

/// _native.pyi 中的签名：类型引用 _types 中的 TypedDict。
fn py_signature_native(m: &syn::ImplItemFn, is_async: bool) -> Option<String> {
    let name = m.sig.ident.to_string();
    if name == "new" {
        return Some(format!("def __init__({}) -> None: ...", [vec!["self".to_string()], py_params_py(m).trim_start_matches(", ").to_string()].concat().join(", ")));
    }
    let prefix = if is_async { "async def" } else { "def" };
    let ret = match &m.sig.output {
        syn::ReturnType::Type(_, t) => typed_dict::py_type(result_ok_type(t).unwrap_or(t.as_ref())),
        syn::ReturnType::Default => "None".to_string(),
    };
    Some(format!("{} {}(self{}) -> {}: ...", prefix, name, py_params_py(m), ret))
}
