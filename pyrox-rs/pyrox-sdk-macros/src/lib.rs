//! `pyrox_sdk`：把一个纯 Rust 的 `impl` 块变成 PyO3 模块，开发者只写业务逻辑。
//!
//! 开发者写：
//!
//! ```ignore
//! #[pyrox_class]
//! #[derive(Clone)]
//! struct Client { /* 凭据等字段 */ }
//!
//! #[pyrox_sdk(name = "pyrox_meituan")]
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

use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, ImplItem, ItemImpl, Meta};

#[proc_macro_attribute]
pub fn pyrox_class(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as syn::ItemStruct);
    quote! { #[pyo3::pyclass] #item }.into()
}

#[proc_macro_attribute]
pub fn pyrox_sdk(attr: TokenStream, item: TokenStream) -> TokenStream {
    let module_name = parse_module_name(&attr);
    let item = parse_macro_input!(item as ItemImpl);
    let self_ty = &item.self_ty;

    let mut plain = Vec::new();
    let mut wrapped = Vec::new();
    let mut originals = Vec::new();
    for member in item.items.iter() {
        let ImplItem::Fn(m) = member else { continue };
        if m.sig.asyncness.is_some() {
            // 原始的 async 方法改名为 `<name>_impl`，放在一个普通的 impl 块里；
            // 包装后的同名方法放在 #[pymethods] 中，调用 _impl 版本。
            let mut inner = m.clone();
            inner.sig.ident = quote::format_ident!("{}_impl", m.sig.ident);
            inner.vis = syn::Visibility::Inherited;
            inner.attrs.retain(|a| !a.path().is_ident("pyo3"));
            originals.push(inner);
            wrapped.push(wrap_async_method(m));
        } else {
            plain.push(m.clone());
        }
    }

    let module_fn = quote::format_ident!("{}", module_name);
    quote! {
        impl #self_ty {
            #(#originals)*
        }

        #[pyo3::pymethods]
        impl #self_ty {
            #(#plain)*
            #(#wrapped)*
        }

        #[pyo3::pymodule(name = #module_name)]
        pub fn #module_fn(m: &pyo3::Bound<'_, pyo3::prelude::PyModule>) -> pyo3::PyResult<()> {
            m.add_class::<#self_ty>()?;
            Ok(())
        }
    }
    .into()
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
