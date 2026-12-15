//! Procedural macros for `cordis-plugin-sdk`.
//!
//! Provides:
//! - [`cordis_plugin`]: turns an idiomatic Rust `async fn` into a real
//!   `cordis_core::Plugin` with typed configuration validation, required
//!   service injection, and generation-owned task/effect cleanup.
//! - [`PluginConfig`]: derives a default no-op `cordis_plugin_sdk::PluginConfig`
//!   implementation for configuration structs.
//! - [`cordis_data`]: prepares ordinary Rust structs and enums for cross-boundary
//!   transfer (`#[repr(C)]` / `#[repr(C, u8)]`, `Serialize`/`Deserialize`, and
//!   `CordisData` schema identity) while preserving native Rust `match` ergonomics.
//! - [`cordis_service`]: turns an idiomatic Rust trait (with sync and/or `async fn`
//!   methods) into a `cordis_core::Service` wrapper (`<Trait>Service`) without
//!   manual FFI or serialization glue.

use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{
    Attribute, DeriveInput, FnArg, Ident, Item, ItemFn, ItemTrait, LitStr, Pat, ReturnType, Token,
    TraitItem, Type, bracketed, parse_macro_input,
};

struct PluginArgs {
    name: Option<LitStr>,
    struct_name: Option<Ident>,
    inject: Vec<LitStr>,
    permissions: Vec<LitStr>,
    locales: Option<LitStr>,
    export: Option<bool>,
    safe_unload: Option<bool>,
}

impl Parse for PluginArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut name = None;
        let mut struct_name = None;
        let mut inject = Vec::new();
        let mut seen_inject = false;
        let mut permissions = Vec::new();
        let mut seen_permissions = false;
        let mut locales = None;
        let mut export = None;
        let mut safe_unload = None;

        while !input.is_empty() {
            let key: Ident = input.parse()?;
            if key == "export" {
                if export.is_some() {
                    return Err(syn::Error::new_spanned(
                        key,
                        "duplicate `#[cordis_plugin]` attribute argument `export`",
                    ));
                }
                if input.peek(Token![=]) {
                    input.parse::<Token![=]>()?;
                    let lit: syn::LitBool = input.parse()?;
                    export = Some(lit.value);
                } else {
                    export = Some(true);
                }
            } else if key == "safe_unload" {
                if safe_unload.is_some() {
                    return Err(syn::Error::new_spanned(
                        key,
                        "duplicate `#[cordis_plugin]` attribute argument `safe_unload`",
                    ));
                }
                if input.peek(Token![=]) {
                    input.parse::<Token![=]>()?;
                    let lit: syn::LitBool = input.parse()?;
                    safe_unload = Some(lit.value);
                } else {
                    safe_unload = Some(true);
                }
            } else {
                input.parse::<Token![=]>()?;

                if key == "name" {
                    if name.is_some() {
                        return Err(syn::Error::new_spanned(
                            key,
                            "duplicate `#[cordis_plugin]` attribute argument `name`",
                        ));
                    }
                    name = Some(input.parse::<LitStr>()?);
                } else if key == "struct_name" {
                    if struct_name.is_some() {
                        return Err(syn::Error::new_spanned(
                            key,
                            "duplicate `#[cordis_plugin]` attribute argument `struct_name`",
                        ));
                    }
                    struct_name = Some(input.parse::<Ident>()?);
                } else if key == "inject" {
                    if seen_inject {
                        return Err(syn::Error::new_spanned(
                            key,
                            "duplicate `#[cordis_plugin]` attribute argument `inject`",
                        ));
                    }
                    seen_inject = true;
                    let content;
                    bracketed!(content in input);
                    let items: Punctuated<LitStr, Token![,]> =
                        content.parse_terminated(|p| p.parse::<LitStr>(), Token![,])?;
                    inject.extend(items);
                } else if key == "permissions" {
                    if seen_permissions {
                        return Err(syn::Error::new_spanned(
                            key,
                            "duplicate `#[cordis_plugin]` attribute argument `permissions`",
                        ));
                    }
                    seen_permissions = true;
                    let content;
                    bracketed!(content in input);
                    let items: Punctuated<LitStr, Token![,]> =
                        content.parse_terminated(|p| p.parse::<LitStr>(), Token![,])?;
                    permissions.extend(items);
                } else if key == "locales" {
                    if locales.is_some() {
                        return Err(syn::Error::new_spanned(
                            key,
                            "duplicate `#[cordis_plugin]` attribute argument `locales`",
                        ));
                    }
                    locales = Some(input.parse::<LitStr>()?);
                } else {
                    return Err(syn::Error::new_spanned(
                        key,
                        "unsupported `#[cordis_plugin]` attribute argument; expected `name`, `struct_name`, `inject`, `permissions`, `locales`, or `export`",
                    ));
                }
            }

            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }

        Ok(Self {
            name,
            struct_name,
            inject,
            permissions,
            locales,
            export,
            safe_unload,
        })
    }
}

fn validate_plugin_id_str(id: &str, span: proc_macro2::Span) -> syn::Result<()> {
    if id.is_empty() || id.len() > 64 {
        return Err(syn::Error::new(
            span,
            "invalid Cordis plugin ID: must be 1..=64 characters",
        ));
    }
    if id.contains("..") || id.contains('/') || id.contains('\\') || id.contains('\0') {
        return Err(syn::Error::new(
            span,
            "invalid Cordis plugin ID: path traversal or separators (`..`, `/`, `\\`) are forbidden",
        ));
    }
    if id.starts_with('.') || id.ends_with('.') || id.starts_with('-') || id.ends_with('-') {
        return Err(syn::Error::new(
            span,
            "invalid Cordis plugin ID: cannot start or end with `.` or `-`",
        ));
    }
    if !id
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(syn::Error::new(
            span,
            "invalid Cordis plugin ID: must start with a lowercase ASCII letter or digit",
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(syn::Error::new(
            span,
            "invalid Cordis plugin ID: must contain only lowercase ASCII letters, digits, `.`, `_`, or `-`",
        ));
    }
    Ok(())
}

fn validate_locales_lit(lit: &LitStr) -> syn::Result<()> {
    let val = lit.value();
    if val.is_empty()
        || val.starts_with('/')
        || val.contains('\\')
        || val.contains(':')
        || val.contains('\0')
        || val.split('/').any(|seg| seg == "..")
    {
        return Err(syn::Error::new_spanned(
            lit,
            "invalid `locales` path: must be a relative path without `..`, `\\`, `:` (Windows drive-letter paths), or NUL",
        ));
    }
    Ok(())
}

fn validate_permission_id_lit(lit: &LitStr) -> syn::Result<()> {
    let perm = lit.value();
    if perm.is_empty() || perm.len() > 129 {
        return Err(syn::Error::new_spanned(
            lit,
            "invalid Cordis permission ID: must be 1..=129 characters",
        ));
    }
    if perm.contains('*') {
        return Err(syn::Error::new_spanned(
            lit,
            "invalid Cordis permission ID: wildcards (`*`) are forbidden",
        ));
    }
    if perm.contains("..") {
        return Err(syn::Error::new_spanned(
            lit,
            "invalid Cordis permission ID: `..` is forbidden",
        ));
    }
    let Some((ns, action)) = perm.split_once(':') else {
        return Err(syn::Error::new_spanned(
            lit,
            "invalid Cordis permission ID: must follow `<namespace>:<action>` format",
        ));
    };
    if ns.is_empty() || action.is_empty() || action.contains(':') {
        return Err(syn::Error::new_spanned(
            lit,
            "invalid Cordis permission ID: expected exactly one `:` separating non-empty namespace and action",
        ));
    }
    let valid_seg = |seg: &str| {
        let bytes = seg.as_bytes();
        bytes
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && !seg.ends_with('.')
            && !seg.ends_with('-')
            && bytes.iter().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            })
    };
    if ns.len() > 64 || action.len() > 64 || !valid_seg(ns) || !valid_seg(action) {
        return Err(syn::Error::new_spanned(
            lit,
            "invalid Cordis permission ID: namespace and action must start with `[a-z0-9]`, not end with `.` or `-`, and contain only `[a-z0-9._-]`",
        ));
    }
    Ok(())
}

/// Annotates an idiomatic Rust plugin entrypoint function and generates a
/// zero-sized `cordis_core::Plugin` type ready for static mounting or loader
/// registration.
#[proc_macro_attribute]
pub fn cordis_plugin(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as PluginArgs);
    let func = parse_macro_input!(item as ItemFn);

    match expand_cordis_plugin(args, func) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn expand_cordis_plugin(
    args: PluginArgs,
    func: ItemFn,
) -> syn::Result<proc_macro2::TokenStream> {
    if !func.sig.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &func.sig.generics,
            "`#[cordis_plugin]` cannot be applied to generic functions",
        ));
    }
    let vis = &func.vis;
    let fn_ident = &func.sig.ident;
    let struct_ident = args.struct_name.unwrap_or_else(|| fn_ident.clone());
    if let Some(ref name_lit) = args.name {
        validate_plugin_id_str(&name_lit.value(), name_lit.span())?;
    } else {
        validate_plugin_id_str(&fn_ident.to_string(), fn_ident.span())?;
    }
    if let Some(ref locales_lit) = args.locales {
        validate_locales_lit(locales_lit)?;
    }
    for perm_lit in &args.permissions {
        validate_permission_id_lit(perm_lit)?;
    }
    let plugin_name = args
        .name
        .map(|lit| lit.value())
        .unwrap_or_else(|| fn_ident.to_string());
    let declared_permissions: Vec<String> = args.permissions.iter().map(|p| p.value()).collect();
    let locales_expr = match &args.locales {
        Some(lit) => {
            let val = lit.value();
            quote! { ::core::option::Option::Some(#val) }
        }
        None => quote! { ::core::option::Option::None },
    };
    let inner_fn_ident = format_ident!("__cordis_plugin_apply_{}", fn_ident);

    let is_async = func.sig.asyncness.is_some();

    let mut params = func.sig.inputs.iter();
    let Some(first_arg) = params.next() else {
        return Err(syn::Error::new_spanned(
            &func.sig,
            "`#[cordis_plugin]` function must take at least `(ctx: Context)`",
        ));
    };
    if matches!(first_arg, FnArg::Receiver(_)) {
        return Err(syn::Error::new_spanned(
            first_arg,
            "`#[cordis_plugin]` cannot be applied to methods taking `self`",
        ));
    }

    let config_ty: Option<Type> = match params.next() {
        None => None,
        Some(FnArg::Typed(pat_ty)) => Some((*pat_ty.ty).clone()),
        Some(FnArg::Receiver(recv)) => {
            return Err(syn::Error::new_spanned(
                recv,
                "unexpected `self` parameter in `#[cordis_plugin]` function",
            ));
        }
    };

    if let Some(extra) = params.next() {
        return Err(syn::Error::new_spanned(
            extra,
            "`#[cordis_plugin]` function accepts at most 2 parameters: `(ctx: Context)` or `(ctx: Context, cfg: Config)`",
        ));
    }

    let doc_attrs: Vec<_> = func
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("doc"))
        .collect();

    let mut inner_func = func.clone();
    inner_func.vis = syn::Visibility::Inherited;
    inner_func.sig.ident = inner_fn_ident.clone();
    inner_func.attrs.retain(|attr| !attr.path().is_ident("doc"));

    let inject_calls = args.inject.iter().map(|service| {
        quote! { spec = spec.require(#service); }
    });
    let inject_stabby_pushes = args.inject.iter().map(|service| {
        quote! {
            inject.push(::cordis_plugin_sdk::__private::stabby::string::String::from(
                ::std::string::String::from(#service)
            ));
        }
    });

    let should_export = args.export.unwrap_or(cfg!(feature = "cdylib-export"));
    let should_export_wasm = args.export.unwrap_or(cfg!(feature = "wasm-component"));

    let inject_wasm_pushes = args.inject.iter().map(|service| {
        quote! {
            inject.push(::std::string::String::from(#service));
        }
    });

    let (config_type_tokens, prepare_body, apply_call, stabby_apply_closure, wasm_activate_body) = match config_ty {
        Some(ty) => {
            let call = if is_async {
                quote! { #inner_fn_ident(sdk_ctx, input.clone()).await }
            } else {
                quote! { #inner_fn_ident(sdk_ctx, input.clone()) }
            };
            let stabby_closure = if is_async {
                quote! {
                    |sdk_ctx, cfg| async move {
                        #inner_fn_ident(sdk_ctx, cfg).await.map_err(::core::convert::Into::into)
                    }
                }
            } else {
                quote! {
                    |sdk_ctx, cfg| async move {
                        #inner_fn_ident(sdk_ctx, cfg).map_err(::core::convert::Into::into)
                    }
                }
            };
            let wasm_call = if is_async {
                quote! { #inner_fn_ident(ctx, cfg).await.map_err(::core::convert::Into::into) }
            } else {
                quote! { #inner_fn_ident(ctx, cfg).map_err(::core::convert::Into::into) }
            };
            let wasm_body = quote! {
                if config_bytes.len() > ::cordis_plugin_sdk::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES {
                    let len = config_bytes.len();
                    return ::std::boxed::Box::pin(async move {
                        ::core::result::Result::Err(
                            ::cordis_plugin_sdk::PluginError::with_code(
                                "cordis/payload-too-large",
                                ::std::format!(
                                    "portable payload of {} bytes exceeds limit of {} bytes",
                                    len,
                                    ::cordis_plugin_sdk::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES
                                ),
                            ),
                        )
                    });
                }
                let bytes = config_bytes.to_vec();
                ::std::boxed::Box::pin(async move {
                    let cfg: #ty = match config_codec {
                        ::cordis_plugin_sdk::WireCodec::Cbor => {
                            ::cordis_plugin_sdk::decode_cbor(&bytes)?
                        }
                        ::cordis_plugin_sdk::WireCodec::Json => {
                            if bytes.is_empty() {
                                ::cordis_plugin_sdk::decode_json(b"null")?
                            } else {
                                ::cordis_plugin_sdk::decode_json(&bytes)?
                            }
                        }
                        ::cordis_plugin_sdk::WireCodec::Postcard => {
                            ::cordis_plugin_sdk::decode_postcard(&bytes)?
                        }
                        ::cordis_plugin_sdk::WireCodec::Rkyv => {
                            return ::core::result::Result::Err(
                                ::cordis_plugin_sdk::PluginError::with_code(
                                    "cordis/unsupported-codec",
                                    "plugin config does not support rkyv wire decoding; use json, cbor, or postcard",
                                ),
                            );
                        }
                    };
                    <#ty as ::cordis_plugin_sdk::PluginConfig>::validate(&cfg)?;
                    #wasm_call
                })
            };
            (
                quote! { #ty },
                quote! {
                    <#ty as ::cordis_plugin_sdk::PluginConfig>::validate(&config)?;
                    ::core::result::Result::Ok(config)
                },
                call,
                stabby_closure,
                wasm_body,
            )
        }
        None => {
            let call = if is_async {
                quote! { #inner_fn_ident(sdk_ctx).await }
            } else {
                quote! { #inner_fn_ident(sdk_ctx) }
            };
            let stabby_closure = if is_async {
                quote! {
                    |sdk_ctx, (): ()| async move {
                        #inner_fn_ident(sdk_ctx).await.map_err(::core::convert::Into::into)
                    }
                }
            } else {
                quote! {
                    |sdk_ctx, (): ()| async move {
                        #inner_fn_ident(sdk_ctx).map_err(::core::convert::Into::into)
                    }
                }
            };
            let wasm_call = if is_async {
                quote! { #inner_fn_ident(ctx).await.map_err(::core::convert::Into::into) }
            } else {
                quote! { #inner_fn_ident(ctx).map_err(::core::convert::Into::into) }
            };
            let wasm_body = quote! {
                let _ = (config_codec, config_bytes);
                ::std::boxed::Box::pin(async move { #wasm_call })
            };
            (
                quote! { () },
                quote! { ::core::result::Result::Ok(()) },
                call,
                stabby_closure,
                wasm_body,
            )
        }
    };

    let abi_flags_expr = match args.safe_unload {
        Some(false) => quote! { 0u32 },
        Some(true) | None => quote! { ::cordis_plugin_sdk::__private::default_abi_plugin_flags() },
    };
    let stabby_export_mod_ident = format_ident!("__cordis_stabby_export_{}", fn_ident);
    let stabby_cfg_alias_ident = format_ident!("__cordis_stabby_cfg_{}", fn_ident);
    let stabby_export_tokens = if should_export {
        quote! {
            #[cfg(not(target_arch = "wasm32"))]
            #[doc(hidden)]
            #[allow(non_camel_case_types)]
            type #stabby_cfg_alias_ident = #config_type_tokens;

            #[cfg(not(target_arch = "wasm32"))]
            #[doc(hidden)]
            #[allow(non_snake_case, unused_imports)]
            mod #stabby_export_mod_ident {
                use super::*;
                use ::cordis_plugin_sdk::__private::stabby;

                extern "C" fn __cordis_prepare(
                    cfg_ptr: *const u8,
                    cfg_len: usize,
                ) -> ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::AbiStatus {
                    ::cordis_plugin_sdk::__private::run_stabby_prepare::<super::#stabby_cfg_alias_ident>(
                        cfg_ptr,
                        cfg_len,
                    )
                }

                extern "C" fn __cordis_apply(
                    host: ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::AbiHostContext,
                    cfg_ptr: *const u8,
                    cfg_len: usize,
                ) -> stabby::future::DynFuture<
                    'static,
                    ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::AbiStatus,
                > {
                    ::cordis_plugin_sdk::__private::run_stabby_apply::<super::#stabby_cfg_alias_ident, _, _>(
                        host,
                        cfg_ptr,
                        cfg_len,
                        #stabby_apply_closure,
                    )
                }

                #[unsafe(no_mangle)]
                pub extern "C" fn cordis_stabby_plugin_entry_v1(
                ) -> ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::AbiPluginDescriptor
                {
                    let mut inject = stabby::vec::Vec::new();
                    #(#inject_stabby_pushes)*
                    ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::AbiPluginDescriptor {
                        abi_version: ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::ABI_VERSION,
                        flags: #abi_flags_expr,
                        name: stabby::string::String::from(::std::string::String::from(#plugin_name)),
                        inject,
                        prepare: __cordis_prepare,
                        apply: __cordis_apply,
                    }
                }

                #[unsafe(no_mangle)]
                pub extern "C" fn cordis_stabby_plugin_entry_v1_stabbied_v3(
                    report: &stabby::abi::report::TypeReport,
                ) -> ::core::option::Option<
                    ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::PluginEntryFn,
                > {
                    <::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::PluginEntryFn as stabby::IStable>::REPORT
                        .is_compatible(report)
                        .then_some(cordis_stabby_plugin_entry_v1)
                }

                #[unsafe(no_mangle)]
                pub extern "C" fn cordis_stabby_plugin_entry_v1_stabbied_v3_report(
                ) -> &'static stabby::abi::report::TypeReport {
                    <::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::PluginEntryFn as stabby::IStable>::REPORT
                }
            }
        }
    } else {
        quote! {}
    };

    let wasm_export_tokens = if should_export_wasm {
        quote! {
            impl ::cordis_plugin_sdk::WasmGuestPlugin for #struct_ident {
                fn descriptor() -> ::cordis_plugin_sdk::WasmGuestDescriptor {
                    let mut inject = ::std::vec::Vec::new();
                    #(#inject_wasm_pushes)*
                    ::cordis_plugin_sdk::WasmGuestDescriptor {
                        id: ::std::string::String::from(#plugin_name),
                        name: ::std::string::String::from(#plugin_name),
                        version: ::core::env!("CARGO_PKG_VERSION"),
                        world: "cordis:plugin@0.2.0",
                        codecs: ::cordis_plugin_sdk::RUST_WASM_CODECS.to_vec(),
                        config_codecs: ::cordis_plugin_sdk::CONFIG_CODECS.to_vec(),
                        required_capabilities: Self::DECLARED_PERMISSIONS
                            .iter()
                            .map(|perm| ::std::string::String::from(*perm))
                            .collect(),
                        inject,
                    }
                }

                fn activate_portable(
                    ctx: ::cordis_plugin_sdk::Context,
                    config_codec: ::cordis_plugin_sdk::WireCodec,
                    config_bytes: &[u8],
                ) -> ::std::pin::Pin<
                    ::std::boxed::Box<
                        dyn ::core::future::Future<
                                Output = ::core::result::Result<(), ::cordis_plugin_sdk::PluginError>,
                            > + ::core::marker::Send,
                    >,
                > {
                    #wasm_activate_body
                }
            }
        }
    } else {
        quote! {}
    };

    let core_plugin_impl = if cfg!(feature = "host-static") {
        quote! {
            impl ::cordis_plugin_sdk::__private::cordis_core::Plugin for #struct_ident {
                type Config = #config_type_tokens;
                type Input = #config_type_tokens;
                type PrepareError = ::cordis_plugin_sdk::ConfigError;
                type ApplyError = ::cordis_plugin_sdk::PluginError;

                fn name(&self) -> ::std::borrow::Cow<'_, str> {
                    ::std::borrow::Cow::Borrowed(#plugin_name)
                }

                fn inject(&self) -> ::cordis_plugin_sdk::__private::cordis_core::InjectSpec {
                    let mut spec = ::cordis_plugin_sdk::__private::cordis_core::InjectSpec::none();
                    #(#inject_calls)*
                    spec
                }

                fn prepare(
                    &self,
                    config: Self::Config,
                ) -> ::core::result::Result<Self::Input, Self::PrepareError> {
                    #prepare_body
                }

                fn apply(
                    &self,
                    ctx: ::cordis_plugin_sdk::__private::cordis_core::Context,
                    input: &Self::Input,
                ) -> impl ::core::future::Future<
                    Output = ::core::result::Result<(), Self::ApplyError>,
                > + Send {
                    let input = input.clone();
                    async move {
                        let sdk_ctx = ::cordis_plugin_sdk::Context::from_core(ctx);
                        let result = #apply_call;
                        result.map_err(::core::convert::Into::into)
                    }
                }
            }
        }
    } else {
        quote! {}
    };

    Ok(quote! {
        #(#doc_attrs)*
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, Default)]
        #vis struct #struct_ident;

        impl #struct_ident {
            /// Declared static permission identifiers for this plugin.
            pub const DECLARED_PERMISSIONS: &'static [&'static str] = &[#(#declared_permissions),*];
            /// Optional relative path to the plugin's `locales` directory.
            pub const LOCALES_PATH: ::core::option::Option<&'static str> = #locales_expr;
        }

        #inner_func

        #core_plugin_impl

        #wasm_export_tokens
        #stabby_export_tokens
    })
}

struct FieldSerdeAttrs {
    rename: Option<String>,
    has_default: bool,
    skip: bool,
    flatten: bool,
}

struct ContainerSerdeAttrs {
    rename_all: Option<String>,
    has_default: bool,
}

fn parse_container_serde_attrs(attrs: &[Attribute]) -> ContainerSerdeAttrs {
    let mut rename_all: Option<String> = None;
    let mut has_default = false;

    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("default") {
                has_default = true;
                if meta.input.peek(Token![=]) {
                    let _: syn::Expr = meta.value()?.parse()?;
                }
            } else if meta.path.is_ident("rename_all") {
                if meta.input.peek(Token![=]) {
                    let lit: LitStr = meta.value()?.parse()?;
                    rename_all = Some(lit.value());
                } else if meta.input.peek(syn::token::Paren) {
                    let mut de_rule: Option<String> = None;
                    meta.parse_nested_meta(|nested| {
                        if nested.path.is_ident("deserialize") && nested.input.peek(Token![=]) {
                            let lit: LitStr = nested.value()?.parse()?;
                            de_rule = Some(lit.value());
                        } else if nested.input.peek(Token![=]) {
                            let _: syn::Expr = nested.value()?.parse()?;
                        }
                        Ok(())
                    })?;
                    if let Some(rule) = de_rule {
                        rename_all = Some(rule);
                    }
                }
            } else if meta.input.peek(Token![=]) {
                let _: syn::Expr = meta.value()?.parse()?;
            } else if meta.input.peek(syn::token::Paren) {
                let content;
                syn::parenthesized!(content in meta.input);
                let _ = content.parse::<proc_macro2::TokenStream>();
            }
            Ok(())
        });
    }

    ContainerSerdeAttrs {
        rename_all,
        has_default,
    }
}

fn apply_serde_rename_all(ident: &str, rule: &str) -> String {
    match rule {
        "lowercase" => ident.to_ascii_lowercase(),
        "UPPERCASE" | "SCREAMING_SNAKE_CASE" => ident.to_ascii_uppercase(),
        "PascalCase" => {
            let mut out = String::with_capacity(ident.len());
            for seg in ident.split('_') {
                if seg.is_empty() {
                    continue;
                }
                let mut chars = seg.chars();
                if let Some(first) = chars.next() {
                    out.push(first.to_ascii_uppercase());
                    out.push_str(chars.as_str());
                }
            }
            out
        }
        "camelCase" => {
            let mut out = String::with_capacity(ident.len());
            let mut first_seg = true;
            for seg in ident.split('_') {
                if seg.is_empty() {
                    continue;
                }
                let mut chars = seg.chars();
                if let Some(first) = chars.next() {
                    if first_seg {
                        out.push(first.to_ascii_lowercase());
                        first_seg = false;
                    } else {
                        out.push(first.to_ascii_uppercase());
                    }
                    out.push_str(chars.as_str());
                }
            }
            out
        }
        "snake_case" => ident.to_owned(),
        "kebab-case" => ident.replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => ident.to_ascii_uppercase().replace('_', "-"),
        _ => ident.to_owned(),
    }
}

fn parse_field_serde_attrs(attrs: &[Attribute]) -> FieldSerdeAttrs {
    let mut rename: Option<String> = None;
    let mut has_default = false;
    let mut skip = false;
    let mut flatten = false;

    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") || meta.path.is_ident("skip_deserializing") {
                skip = true;
            } else if meta.path.is_ident("flatten") {
                flatten = true;
            } else if meta.path.is_ident("default") {
                has_default = true;
                if meta.input.peek(Token![=]) {
                    let _: syn::Expr = meta.value()?.parse()?;
                }
            } else if meta.path.is_ident("rename") {
                if meta.input.peek(Token![=]) {
                    let lit: LitStr = meta.value()?.parse()?;
                    rename = Some(lit.value());
                } else if meta.input.peek(syn::token::Paren) {
                    let mut de_name: Option<String> = None;
                    meta.parse_nested_meta(|nested| {
                        if nested.path.is_ident("deserialize") && nested.input.peek(Token![=]) {
                            let lit: LitStr = nested.value()?.parse()?;
                            de_name = Some(lit.value());
                        } else if nested.input.peek(Token![=]) {
                            let _: syn::Expr = nested.value()?.parse()?;
                        }
                        Ok(())
                    })?;
                    if let Some(name) = de_name {
                        rename = Some(name);
                    }
                }
            } else if meta.input.peek(Token![=]) {
                let _: syn::Expr = meta.value()?.parse()?;
            } else if meta.input.peek(syn::token::Paren) {
                let content;
                syn::parenthesized!(content in meta.input);
                let _ = content.parse::<proc_macro2::TokenStream>();
            }
            Ok(())
        });
    }

    FieldSerdeAttrs {
        rename,
        has_default,
        skip,
        flatten,
    }
}

fn extract_option_inner_type(ty: &Type) -> Option<&Type> {
    let mut current = ty;
    while let Type::Group(group) = current {
        current = &group.elem;
    }
    let Type::Path(type_path) = current else {
        return None;
    };
    if type_path.qself.is_some() {
        return None;
    }
    let segments = &type_path.path.segments;
    let is_option_path = match segments.len() {
        1 => segments[0].ident == "Option",
        3 => {
            (segments[0].ident == "std" || segments[0].ident == "core")
                && segments[1].ident == "option"
                && segments[2].ident == "Option"
        }
        _ => false,
    };
    if !is_option_path {
        return None;
    }
    let last = segments.last()?;
    let syn::PathArguments::AngleBracketed(ref angle_args) = last.arguments else {
        return None;
    };
    if angle_args.args.len() != 1 {
        return None;
    }
    match angle_args.args.first()? {
        syn::GenericArgument::Type(inner) => Some(inner),
        _ => None,
    }
}

/// Derives [`cordis_plugin_sdk::PluginConfig`] with automatic JSON Schema
/// Draft 2020-12 generation for configuration structs.
#[proc_macro_derive(PluginConfig)]
pub fn derive_plugin_config(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let ident = &input.ident;
    let title = ident.to_string();
    let container_serde = parse_container_serde_attrs(&input.attrs);
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let schema_body = match &input.data {
        syn::Data::Struct(data_struct) => match &data_struct.fields {
            syn::Fields::Named(fields) => {
                let mut field_inserts = Vec::new();
                let mut has_flatten = false;
                for field in &fields.named {
                    let field_ident = field.ident.as_ref().expect("named field");
                    let field_ty = &field.ty;
                    let field_serde = parse_field_serde_attrs(&field.attrs);
                    if field_serde.skip {
                        continue;
                    }
                    if field_serde.flatten {
                        has_flatten = true;
                        continue;
                    }
                    let has_serde_default = field_serde.has_default || container_serde.has_default;
                    let raw_ident = field_ident.to_string();
                    let base_name = raw_ident.strip_prefix("r#").unwrap_or(&raw_ident);
                    let field_name = field_serde.rename.unwrap_or_else(|| {
                        container_serde
                            .rename_all
                            .as_deref()
                            .map(|rule| apply_serde_rename_all(base_name, rule))
                            .unwrap_or_else(|| base_name.to_owned())
                    });
                    let doc_lines: Vec<String> = field
                        .attrs
                        .iter()
                        .filter_map(|attr| {
                            if !attr.path().is_ident("doc") {
                                return None;
                            }
                            if let syn::Meta::NameValue(nv) = &attr.meta
                                && let syn::Expr::Lit(syn::ExprLit {
                                    lit: syn::Lit::Str(s),
                                    ..
                                }) = &nv.value
                            {
                                return Some(s.value().trim().to_owned());
                            }
                            None
                        })
                        .collect();
                    let description = doc_lines.join(" ");
                    let desc_stmt = if description.is_empty() {
                        quote! {}
                    } else {
                        quote! {
                            if let ::core::option::Option::Some(obj) = field_schema.as_object_mut() {
                                obj.insert(
                                    ::std::string::String::from("description"),
                                    ::cordis_plugin_sdk::__private::serde_json::Value::String(
                                        ::std::string::String::from(#description),
                                    ),
                                );
                            }
                        }
                    };
                    if let ::core::option::Option::Some(inner_ty) =
                        extract_option_inner_type(field_ty)
                    {
                        let schema_binding = if description.is_empty() {
                            quote! {
                                let field_schema = ::cordis_plugin_sdk::__private::serde_json::json!({
                                    "anyOf": [
                                        __inner_schema,
                                        { "type": "null" }
                                    ]
                                });
                            }
                        } else {
                            quote! {
                                let mut field_schema = ::cordis_plugin_sdk::__private::serde_json::json!({
                                    "anyOf": [
                                        __inner_schema,
                                        { "type": "null" }
                                    ]
                                });
                            }
                        };
                        field_inserts.push(quote! {
                            let __field_probe = ::cordis_plugin_sdk::__private::ConfigFieldSchemaProbe::<#inner_ty>::new();
                            #[allow(clippy::needless_borrow)]
                            let __inner_schema = (&__field_probe).field_schema();
                            #schema_binding
                            #desc_stmt
                            properties.insert(::std::string::String::from(#field_name), field_schema);
                        });
                    } else {
                        let req_stmt = if has_serde_default {
                            quote! {}
                        } else {
                            quote! {
                                #[allow(clippy::needless_borrow)]
                                if (&__field_probe).is_required() {
                                    required.push(::cordis_plugin_sdk::__private::serde_json::Value::String(
                                        ::std::string::String::from(#field_name),
                                    ));
                                }
                            }
                        };
                        let schema_binding = if description.is_empty() {
                            quote! {
                                #[allow(clippy::needless_borrow)]
                                let field_schema = (&__field_probe).field_schema();
                            }
                        } else {
                            quote! {
                                #[allow(clippy::needless_borrow)]
                                let mut field_schema = (&__field_probe).field_schema();
                            }
                        };
                        field_inserts.push(quote! {
                            let __field_probe = ::cordis_plugin_sdk::__private::ConfigFieldSchemaProbe::<#field_ty>::new();
                            #schema_binding
                            #desc_stmt
                            properties.insert(::std::string::String::from(#field_name), field_schema);
                            #req_stmt
                        });
                    }
                }
                let additional_properties = if has_flatten {
                    quote! {}
                } else {
                    quote! { "additionalProperties": false, }
                };
                quote! {
                    #[allow(unused_imports)]
                    use ::cordis_plugin_sdk::__private::{
                        ConfigFieldSchemaDirect as _, ConfigFieldSchemaFallback as _,
                    };
                    #[allow(unused_mut)]
                    let mut properties = ::cordis_plugin_sdk::__private::serde_json::Map::new();
                    #[allow(unused_mut)]
                    let mut required: ::std::vec::Vec<::cordis_plugin_sdk::__private::serde_json::Value> = ::std::vec::Vec::new();
                    #(#field_inserts)*
                    ::cordis_plugin_sdk::__private::serde_json::json!({
                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                        "title": #title,
                        "type": "object",
                        "properties": properties,
                        "required": required,
                        #additional_properties
                    })
                }
            }
            syn::Fields::Unit => quote! {
                ::cordis_plugin_sdk::__private::serde_json::json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "title": #title,
                    "type": "null",
                })
            },
            syn::Fields::Unnamed(_) => quote! {
                ::cordis_plugin_sdk::__private::serde_json::json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "title": #title,
                    "type": "array",
                })
            },
        },
        _ => quote! {
            ::cordis_plugin_sdk::__private::serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "title": #title,
            })
        },
    };

    quote! {
        impl #impl_generics ::cordis_plugin_sdk::PluginConfig for #ident #ty_generics #where_clause {
            fn json_schema() -> ::cordis_plugin_sdk::__private::serde_json::Value {
                #schema_body
            }
        }

        impl #impl_generics ::cordis_plugin_sdk::permissions::ConfigFieldSchema for #ident #ty_generics #where_clause {
            fn field_schema() -> ::cordis_plugin_sdk::__private::serde_json::Value {
                <Self as ::cordis_plugin_sdk::PluginConfig>::json_schema()
            }

            fn is_required() -> bool {
                true
            }
        }
    }
    .into()
}

/// Guards a service method or helper function by requiring the active caller
/// to hold the specified custom or built-in permission (`<namespace>:<action>`).
///
/// Expands to a fail-closed check via
/// `::cordis_plugin_sdk::permissions::require_caller_permission(...)` at the
/// start of the function body.
#[proc_macro_attribute]
pub fn cordis_require_permission(attr: TokenStream, item: TokenStream) -> TokenStream {
    let perm_lit = parse_macro_input!(attr as LitStr);
    if let Err(err) = validate_permission_id_lit(&perm_lit) {
        return err.to_compile_error().into();
    }
    let mut func = parse_macro_input!(item as ItemFn);
    let perm_val = perm_lit.value();
    let check_stmt: syn::Stmt = syn::parse_quote! {
        ::cordis_plugin_sdk::permissions::require_caller_permission(#perm_val)?;
    };
    func.block.stmts.insert(0, check_stmt);
    quote!(#func).into()
}

fn has_attr(attrs: &[Attribute], name: &str) -> bool {
    attrs.iter().any(|attr| attr.path().is_ident(name))
}

fn existing_derive_names(attrs: &[Attribute]) -> Vec<String> {
    let mut names = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("derive") {
            let _ = attr.parse_nested_meta(|meta| {
                let segs: Vec<String> = meta
                    .path
                    .segments
                    .iter()
                    .map(|seg| seg.ident.to_string())
                    .collect();
                if segs.len() == 1 {
                    names.push(segs[0].clone());
                } else if let Some(last) = segs.last() {
                    let is_rkyv = segs.iter().any(|seg| seg == "rkyv");
                    if is_rkyv && matches!(last.as_str(), "Serialize" | "Deserialize") {
                        names.push(format!("rkyv::{last}"));
                    } else {
                        names.push(last.clone());
                    }
                }
                Ok(())
            });
        }
    }
    names
}

/// Marks a struct or enum as a Cordis boundary DTO.
///
/// Automatically applies a stable C-compatible layout (`#[repr(C)]` for
/// structs and `#[repr(C, u8)]` for enums to preserve native Rust `match`
/// ergonomics), derives `Clone`, `Debug`, `Serialize`, and `Deserialize` when
/// not already present, and implements `cordis_plugin_sdk::CordisData`.
#[proc_macro_attribute]
pub fn cordis_data(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as Item);
    match expand_cordis_data(item) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn has_attr_with_key(attrs: &[Attribute], attr_name: &str, key_name: &str) -> bool {
    use syn::ext::IdentExt as _;
    use syn::parse::discouraged::Speculative as _;

    for attr in attrs {
        if !attr.path().is_ident(attr_name) {
            continue;
        }
        let mut found = false;
        let _ = attr.parse_args_with(|input: syn::parse::ParseStream<'_>| {
            while !input.is_empty() {
                let mut is_single_ident = !input.peek(Token![::]);
                if input.peek(Token![::]) {
                    let _ = input.parse::<Token![::]>()?;
                }
                let first = syn::Ident::parse_any(input)?;
                while input.peek(Token![::]) {
                    is_single_ident = false;
                    let _ = input.parse::<Token![::]>()?;
                    let _ = syn::Ident::parse_any(input)?;
                }
                if is_single_ident && first == key_name {
                    found = true;
                }
                if input.peek(Token![=]) {
                    let _ = input.parse::<Token![=]>()?;
                    let ty_fork = input.fork();
                    if ty_fork.parse::<syn::Type>().is_ok()
                        && (ty_fork.is_empty() || ty_fork.peek(Token![,]))
                    {
                        input.advance_to(&ty_fork);
                    } else {
                        let expr_fork = input.fork();
                        if expr_fork.parse::<syn::Expr>().is_ok()
                            && (expr_fork.is_empty() || expr_fork.peek(Token![,]))
                        {
                            input.advance_to(&expr_fork);
                        } else {
                            let mut angle_depth = 0usize;
                            while !input.is_empty() {
                                if angle_depth == 0 && input.peek(Token![,]) {
                                    break;
                                }
                                if input.peek(Token![<]) {
                                    angle_depth += 1;
                                } else if input.peek(Token![>]) {
                                    angle_depth = angle_depth.saturating_sub(1);
                                }
                                let _: proc_macro2::TokenTree = input.parse()?;
                            }
                        }
                    }
                } else if input.peek(syn::token::Paren) {
                    let content;
                    syn::parenthesized!(content in input);
                    let _ = content.parse::<proc_macro2::TokenStream>();
                }
                if input.peek(Token![,]) {
                    let _ = input.parse::<Token![,]>()?;
                } else {
                    break;
                }
            }
            Ok(())
        });
        if found {
            return true;
        }
    }
    false
}

fn build_field_report_chain(
    fields: &[(String, proc_macro2::TokenStream)],
) -> proc_macro2::TokenStream {
    let mut chain = quote! { ::core::option::Option::None };
    for (name, ty_report) in fields.iter().rev() {
        chain = quote! {
            ::core::option::Option::Some(&const {
                ::cordis_plugin_sdk::abi_report::field(
                    #name,
                    #ty_report,
                    #chain,
                )
            })
        };
    }
    chain
}

fn build_cordis_data_where_clauses(
    generics: &syn::Generics,
) -> (
    proc_macro2::TokenStream,
    proc_macro2::TokenStream,
    proc_macro2::TokenStream,
) {
    let where_clause = generics.where_clause.as_ref();
    let has_type_params = generics.type_params().next().is_some();

    let mut data_predicates = Vec::new();
    let mut ffi_predicates = Vec::new();
    let mut portable_predicates = Vec::new();
    if let Some(wc) = where_clause {
        for p in &wc.predicates {
            data_predicates.push(quote! { #p });
            ffi_predicates.push(quote! { #p });
            portable_predicates.push(quote! { #p });
        }
    }
    for tp in generics.type_params() {
        let tp_ident = &tp.ident;
        data_predicates.push(quote! {
            #tp_ident: ::core::clone::Clone
                + ::core::fmt::Debug
                + ::cordis_plugin_sdk::__private::serde::Serialize
                + ::cordis_plugin_sdk::__private::serde::de::DeserializeOwned
                + ::core::marker::Send
                + ::core::marker::Sync
                + 'static
        });
        ffi_predicates.push(quote! { #tp_ident: ::cordis_plugin_sdk::CordisFfiTransfer });
    }
    if has_type_params {
        portable_predicates.push(quote! {
            Self: ::cordis_plugin_sdk::__private::serde::Serialize
                + ::cordis_plugin_sdk::__private::serde::de::DeserializeOwned
                + for<'__cordis_a> ::cordis_plugin_sdk::__private::rkyv::Serialize<
                    ::cordis_plugin_sdk::__private::rkyv::api::high::HighSerializer<
                        ::cordis_plugin_sdk::__private::rkyv::util::AlignedVec,
                        ::cordis_plugin_sdk::__private::rkyv::ser::allocator::ArenaHandle<'__cordis_a>,
                        ::cordis_plugin_sdk::__private::rkyv::rancor::Error,
                    >,
                >
                + ::cordis_plugin_sdk::__private::rkyv::Archive
        });
        portable_predicates.push(quote! {
            <Self as ::cordis_plugin_sdk::__private::rkyv::Archive>::Archived:
                for<'__cordis_a> ::cordis_plugin_sdk::__private::rkyv::bytecheck::CheckBytes<
                    ::cordis_plugin_sdk::__private::rkyv::api::high::HighValidator<
                        '__cordis_a,
                        ::cordis_plugin_sdk::__private::rkyv::rancor::Error,
                    >,
                > + ::cordis_plugin_sdk::__private::rkyv::Deserialize<
                    Self,
                    ::cordis_plugin_sdk::__private::rkyv::api::high::HighDeserializer<
                        ::cordis_plugin_sdk::__private::rkyv::rancor::Error,
                    >,
                >
        });
    }

    let to_where = |preds: Vec<proc_macro2::TokenStream>| {
        if preds.is_empty() {
            quote! {}
        } else {
            quote! { where #(#preds),* }
        }
    };
    (
        to_where(data_predicates),
        to_where(ffi_predicates),
        to_where(portable_predicates),
    )
}

fn expand_cordis_data(item: Item) -> syn::Result<proc_macro2::TokenStream> {
    match item {
        Item::Struct(st) => {
            let ident = st.ident.clone();
            let vis = st.vis.clone();
            let abi_ident = format_ident!("__CordisAbi_{}", ident);
            let (impl_generics, ty_generics, _where_clause) = st.generics.split_for_impl();
            let existing = existing_derive_names(&st.attrs);
            let mut extra_derives = Vec::new();
            if !existing.iter().any(|d| d == "Clone") {
                extra_derives.push(quote! { ::core::clone::Clone });
            }
            if !existing.iter().any(|d| d == "Debug") {
                extra_derives.push(quote! { ::core::fmt::Debug });
            }
            if !existing.iter().any(|d| d == "Serialize") {
                extra_derives.push(quote! { ::cordis_plugin_sdk::__private::serde::Serialize });
            }
            if !existing.iter().any(|d| d == "Deserialize") {
                extra_derives.push(quote! { ::cordis_plugin_sdk::__private::serde::Deserialize });
            }
            if !existing.iter().any(|d| d == "Archive") {
                extra_derives.push(quote! { ::cordis_plugin_sdk::__private::rkyv::Archive });
                extra_derives.push(quote! { ::cordis_plugin_sdk::__private::rkyv::Serialize });
                extra_derives.push(quote! { ::cordis_plugin_sdk::__private::rkyv::Deserialize });
            }
            let repr_attr = if has_attr(&st.attrs, "repr") {
                quote! {}
            } else {
                quote! { #[repr(C)] }
            };
            let serde_crate_attr = if has_attr_with_key(&st.attrs, "serde", "crate") {
                quote! {}
            } else {
                quote! { #[serde(crate = "::cordis_plugin_sdk::__private::serde")] }
            };
            let rkyv_crate_attr = if has_attr_with_key(&st.attrs, "rkyv", "crate") {
                quote! {}
            } else {
                quote! { #[rkyv(crate = ::cordis_plugin_sdk::__private::rkyv, attr(allow(missing_docs)))] }
            };
            let derive_attr = if extra_derives.is_empty() {
                quote! {}
            } else {
                quote! { #[derive(#(#extra_derives),*)] }
            };
            let schema_name = ident.to_string();
            let generics_tokens = quote! { #impl_generics };
            let ty_tokens = quote! { #ty_generics };
            let (data_where, ffi_where, portable_where) =
                build_cordis_data_where_clauses(&st.generics);

            let mut report_fields: Vec<(String, proc_macro2::TokenStream)> = Vec::new();
            let (abi_struct_def, into_abi_body, from_abi_body) = match &st.fields {
                syn::Fields::Named(named) => {
                    let mut abi_fields = Vec::new();
                    let mut into_fields = Vec::new();
                    let mut from_fields = Vec::new();
                    for f in &named.named {
                        let fname = f.ident.as_ref().expect("named field has ident");
                        let fty = &f.ty;
                        report_fields.push((
                            fname.to_string(),
                            quote! { <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT },
                        ));
                        abi_fields.push(quote! {
                            #fname: <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi
                        });
                        into_fields.push(quote! {
                            #fname: <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(self.#fname)
                        });
                        from_fields.push(quote! {
                            #fname: <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(abi.#fname)
                        });
                    }
                    (
                        quote! {
                            #[doc(hidden)]
                            #[allow(non_camel_case_types, missing_docs)]
                            #[repr(C)]
                            #vis struct #abi_ident #generics_tokens #ffi_where {
                                #(#abi_fields,)*
                            }
                        },
                        quote! { #abi_ident { #(#into_fields,)* } },
                        quote! { Self { #(#from_fields,)* } },
                    )
                }
                syn::Fields::Unnamed(unnamed) => {
                    let mut abi_fields = Vec::new();
                    let mut into_fields = Vec::new();
                    let mut from_fields = Vec::new();
                    for (idx, f) in unnamed.unnamed.iter().enumerate() {
                        let idx_lit = syn::Index::from(idx);
                        let fty = &f.ty;
                        report_fields.push((
                            idx.to_string(),
                            quote! { <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT },
                        ));
                        abi_fields.push(quote! {
                            <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi
                        });
                        into_fields.push(quote! {
                            <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(self.#idx_lit)
                        });
                        from_fields.push(quote! {
                            <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(abi.#idx_lit)
                        });
                    }
                    (
                        quote! {
                            #[doc(hidden)]
                            #[allow(non_camel_case_types, missing_docs)]
                            #[repr(C)]
                            #vis struct #abi_ident #generics_tokens (#(#abi_fields),*) #ffi_where;
                        },
                        quote! { #abi_ident(#(#into_fields),*) },
                        quote! { Self(#(#from_fields),*) },
                    )
                }
                syn::Fields::Unit => (
                    quote! {
                        #[doc(hidden)]
                        #[allow(non_camel_case_types, missing_docs)]
                        #[repr(C)]
                        #vis struct #abi_ident #generics_tokens #ffi_where;
                    },
                    quote! { #abi_ident },
                    quote! { Self },
                ),
            };
            let struct_report_chain = build_field_report_chain(&report_fields);

            Ok(quote! {
                #repr_attr
                #derive_attr
                #serde_crate_attr
                #rkyv_crate_attr
                #st

                #abi_struct_def

                impl #generics_tokens ::cordis_plugin_sdk::CordisData for #ident #ty_tokens #data_where {
                    const SCHEMA_NAME: &'static str = #schema_name;
                }

                impl #generics_tokens ::cordis_plugin_sdk::CordisFfiTransfer for #ident #ty_tokens #ffi_where {
                    type Abi = #abi_ident #ty_tokens;
                    #[cfg(not(target_arch = "wasm32"))]
                    const ABI_REPORT: &'static ::cordis_plugin_sdk::AbiTypeReport = &const {
                        ::cordis_plugin_sdk::abi_report::struct_report(
                            #schema_name,
                            "cordis.data",
                            #struct_report_chain,
                        )
                    };
                    #[inline]
                    fn into_abi(self) -> Self::Abi { #into_abi_body }
                    #[inline]
                    fn from_abi(abi: Self::Abi) -> Self { #from_abi_body }
                }

                impl #generics_tokens #ident #ty_tokens #portable_where {
                    /// Validates a 16-byte-aligned `rkyv` wire buffer and returns a
                    /// zero-copy [`cordis_plugin_sdk::ArchivedView<Self>`].
                    pub fn access_archived(
                        backing: ::cordis_plugin_sdk::AlignedBytes16,
                    ) -> ::core::result::Result<
                        ::cordis_plugin_sdk::ArchivedView<Self>,
                        ::cordis_plugin_sdk::PluginError,
                    > {
                        ::cordis_plugin_sdk::ArchivedView::<Self>::access(backing)
                    }
                }

                impl #generics_tokens ::cordis_plugin_sdk::CordisPortableCodec for #ident #ty_tokens #portable_where {
                    fn encode_wire(
                        &self,
                        codec: ::cordis_plugin_sdk::WireCodec,
                    ) -> ::core::result::Result<::cordis_plugin_sdk::AlignedBytes16, ::cordis_plugin_sdk::PluginError> {
                        ::cordis_plugin_sdk::encode_multi(self, codec)
                    }

                    fn decode_wire(
                        codec: ::cordis_plugin_sdk::WireCodec,
                        bytes: &[u8],
                    ) -> ::core::result::Result<Self, ::cordis_plugin_sdk::PluginError> {
                        ::cordis_plugin_sdk::decode_multi(codec, bytes)
                    }
                }
            })
        }
        Item::Enum(en) => {
            let ident = en.ident.clone();
            let vis = en.vis.clone();
            let abi_ident = format_ident!("__CordisAbi_{}", ident);
            let (impl_generics, ty_generics, where_clause) = en.generics.split_for_impl();
            let existing = existing_derive_names(&en.attrs);
            let mut extra_derives = Vec::new();
            if !existing.iter().any(|d| d == "Clone") {
                extra_derives.push(quote! { ::core::clone::Clone });
            }
            if !existing.iter().any(|d| d == "Debug") {
                extra_derives.push(quote! { ::core::fmt::Debug });
            }
            if !existing.iter().any(|d| d == "Serialize") {
                extra_derives.push(quote! { ::cordis_plugin_sdk::__private::serde::Serialize });
            }
            if !existing.iter().any(|d| d == "Deserialize") {
                extra_derives.push(quote! { ::cordis_plugin_sdk::__private::serde::Deserialize });
            }
            if !existing.iter().any(|d| d == "Archive") {
                extra_derives.push(quote! { ::cordis_plugin_sdk::__private::rkyv::Archive });
                extra_derives.push(quote! { ::cordis_plugin_sdk::__private::rkyv::Serialize });
                extra_derives.push(quote! { ::cordis_plugin_sdk::__private::rkyv::Deserialize });
            }
            if en.variants.is_empty() {
                return Err(syn::Error::new_spanned(
                    &en.ident,
                    "#[cordis_data] does not support zero-variant enums",
                ));
            }
            let is_fieldless = en
                .variants
                .iter()
                .all(|v| matches!(v.fields, syn::Fields::Unit));
            let abi_repr_attr = if is_fieldless {
                quote! { #[repr(u8)] }
            } else {
                quote! { #[repr(C, u8)] }
            };
            let repr_attr = if has_attr(&en.attrs, "repr") {
                quote! {}
            } else {
                abi_repr_attr.clone()
            };
            let serde_crate_attr = if has_attr_with_key(&en.attrs, "serde", "crate") {
                quote! {}
            } else {
                quote! { #[serde(crate = "::cordis_plugin_sdk::__private::serde")] }
            };
            let rkyv_crate_attr = if has_attr_with_key(&en.attrs, "rkyv", "crate") {
                quote! {}
            } else {
                quote! { #[rkyv(crate = ::cordis_plugin_sdk::__private::rkyv, attr(allow(missing_docs)))] }
            };
            let derive_attr = if extra_derives.is_empty() {
                quote! {}
            } else {
                quote! { #[derive(#(#extra_derives),*)] }
            };
            let schema_name = ident.to_string();

            let _ = where_clause;
            let (data_where, ffi_where, portable_where) =
                build_cordis_data_where_clauses(&en.generics);

            let mut abi_variants = Vec::new();
            let mut into_arms = Vec::new();
            let mut from_arms = Vec::new();
            let mut enum_report_fields: Vec<(String, proc_macro2::TokenStream)> = Vec::new();
            for var in &en.variants {
                let vident = &var.ident;
                let vname = vident.to_string();
                match &var.fields {
                    syn::Fields::Unit => {
                        enum_report_fields.push((
                            vname,
                            quote! { <() as ::cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT },
                        ));
                        abi_variants.push(quote! { #vident });
                        into_arms.push(quote! { Self::#vident => #abi_ident::#vident });
                        from_arms.push(quote! { #abi_ident::#vident => Self::#vident });
                    }
                    syn::Fields::Unnamed(unnamed) => {
                        let mut abi_tys = Vec::new();
                        let mut bindings = Vec::new();
                        let mut into_exprs = Vec::new();
                        let mut from_exprs = Vec::new();
                        let mut variant_fields = Vec::new();
                        for (idx, f) in unnamed.unnamed.iter().enumerate() {
                            let b = format_ident!("__f{}", idx);
                            let fty = &f.ty;
                            variant_fields.push((
                                idx.to_string(),
                                quote! { <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT },
                            ));
                            abi_tys.push(quote! { <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi });
                            bindings.push(b.clone());
                            into_exprs.push(quote! { <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(#b) });
                            from_exprs.push(quote! { <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(#b) });
                        }
                        let variant_chain = build_field_report_chain(&variant_fields);
                        enum_report_fields.push((
                            vname.clone(),
                            quote! {
                                &const {
                                    ::cordis_plugin_sdk::abi_report::struct_report(
                                        #vname,
                                        "cordis.data",
                                        #variant_chain,
                                    )
                                }
                            },
                        ));
                        abi_variants.push(quote! { #vident(#(#abi_tys),*) });
                        into_arms.push(quote! { Self::#vident(#(#bindings),*) => #abi_ident::#vident(#(#into_exprs),*) });
                        from_arms.push(quote! { #abi_ident::#vident(#(#bindings),*) => Self::#vident(#(#from_exprs),*) });
                    }
                    syn::Fields::Named(named) => {
                        let mut abi_fields = Vec::new();
                        let mut bindings = Vec::new();
                        let mut into_fields = Vec::new();
                        let mut from_fields = Vec::new();
                        let mut variant_fields = Vec::new();
                        for f in &named.named {
                            let fname = f.ident.as_ref().expect("named field has ident");
                            let fty = &f.ty;
                            variant_fields.push((
                                fname.to_string(),
                                quote! { <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT },
                            ));
                            abi_fields.push(quote! { #fname: <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi });
                            bindings.push(fname.clone());
                            into_fields.push(quote! { #fname: <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(#fname) });
                            from_fields.push(quote! { #fname: <#fty as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(#fname) });
                        }
                        let variant_chain = build_field_report_chain(&variant_fields);
                        enum_report_fields.push((
                            vname.clone(),
                            quote! {
                                &const {
                                    ::cordis_plugin_sdk::abi_report::struct_report(
                                        #vname,
                                        "cordis.data",
                                        #variant_chain,
                                    )
                                }
                            },
                        ));
                        abi_variants.push(quote! { #vident { #(#abi_fields,)* } });
                        into_arms.push(quote! { Self::#vident { #(#bindings,)* } => #abi_ident::#vident { #(#into_fields,)* } });
                        from_arms.push(quote! { #abi_ident::#vident { #(#bindings,)* } => Self::#vident { #(#from_fields,)* } });
                    }
                }
            }
            let enum_report_chain = build_field_report_chain(&enum_report_fields);

            Ok(quote! {
                #repr_attr
                #derive_attr
                #serde_crate_attr
                #rkyv_crate_attr
                #en

                #[doc(hidden)]
                #[allow(non_camel_case_types, missing_docs)]
                #abi_repr_attr
                #vis enum #abi_ident #impl_generics #ffi_where {
                    #(#abi_variants,)*
                }

                impl #impl_generics ::cordis_plugin_sdk::CordisData for #ident #ty_generics #data_where {
                    const SCHEMA_NAME: &'static str = #schema_name;
                }

                impl #impl_generics ::cordis_plugin_sdk::CordisFfiTransfer for #ident #ty_generics #ffi_where {
                    type Abi = #abi_ident #ty_generics;
                    #[cfg(not(target_arch = "wasm32"))]
                    const ABI_REPORT: &'static ::cordis_plugin_sdk::AbiTypeReport = &const {
                        ::cordis_plugin_sdk::abi_report::enum_report(
                            #schema_name,
                            "cordis.data",
                            #enum_report_chain,
                        )
                    };
                    #[inline]
                    fn into_abi(self) -> Self::Abi {
                        match self {
                            #(#into_arms,)*
                        }
                    }
                    #[inline]
                    fn from_abi(abi: Self::Abi) -> Self {
                        match abi {
                            #(#from_arms,)*
                        }
                    }
                }

                impl #impl_generics #ident #ty_generics #portable_where {
                    /// Validates a 16-byte-aligned `rkyv` wire buffer and returns a
                    /// zero-copy [`cordis_plugin_sdk::ArchivedView<Self>`].
                    pub fn access_archived(
                        backing: ::cordis_plugin_sdk::AlignedBytes16,
                    ) -> ::core::result::Result<
                        ::cordis_plugin_sdk::ArchivedView<Self>,
                        ::cordis_plugin_sdk::PluginError,
                    > {
                        ::cordis_plugin_sdk::ArchivedView::<Self>::access(backing)
                    }
                }

                impl #impl_generics ::cordis_plugin_sdk::CordisPortableCodec for #ident #ty_generics #portable_where {
                    fn encode_wire(
                        &self,
                        codec: ::cordis_plugin_sdk::WireCodec,
                    ) -> ::core::result::Result<::cordis_plugin_sdk::AlignedBytes16, ::cordis_plugin_sdk::PluginError> {
                        ::cordis_plugin_sdk::encode_multi(self, codec)
                    }

                    fn decode_wire(
                        codec: ::cordis_plugin_sdk::WireCodec,
                        bytes: &[u8],
                    ) -> ::core::result::Result<Self, ::cordis_plugin_sdk::PluginError> {
                        ::cordis_plugin_sdk::decode_multi(codec, bytes)
                    }
                }
            })
        }
        other => Err(syn::Error::new_spanned(
            other,
            "`#[cordis_data]` can only be applied to a `struct` or `enum`",
        )),
    }
}

struct ServiceArgs {
    name: LitStr,
    service_struct: Option<Ident>,
    portable: bool,
}

impl Parse for ServiceArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut name = None;
        let mut service_struct = None;
        let mut portable: Option<bool> = None;

        while !input.is_empty() {
            let key: Ident = input.parse()?;
            if key == "portable" {
                if portable.is_some() {
                    return Err(syn::Error::new_spanned(
                        key,
                        "duplicate `#[cordis_service]` attribute argument `portable`",
                    ));
                }
                if input.peek(Token![=]) {
                    input.parse::<Token![=]>()?;
                    let lit: syn::LitBool = input.parse()?;
                    portable = Some(lit.value);
                } else {
                    portable = Some(true);
                }
            } else {
                input.parse::<Token![=]>()?;

                if key == "name" {
                    if name.is_some() {
                        return Err(syn::Error::new_spanned(
                            key,
                            "duplicate `#[cordis_service]` attribute argument `name`",
                        ));
                    }
                    name = Some(input.parse::<LitStr>()?);
                } else if key == "service_struct" {
                    if service_struct.is_some() {
                        return Err(syn::Error::new_spanned(
                            key,
                            "duplicate `#[cordis_service]` attribute argument `service_struct`",
                        ));
                    }
                    service_struct = Some(input.parse::<Ident>()?);
                } else {
                    return Err(syn::Error::new_spanned(
                        key,
                        "unsupported `#[cordis_service]` attribute argument; expected `name`, `service_struct`, or `portable`",
                    ));
                }
            }

            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }

        let Some(name) = name else {
            return Err(syn::Error::new(
                input.span(),
                "`#[cordis_service]` requires `name = \"...\"`",
            ));
        };

        Ok(Self {
            name,
            service_struct,
            portable: portable.unwrap_or(false),
        })
    }
}

/// Annotates an idiomatic Rust service trait (supporting both sync and
/// `async fn` methods) and generates a `<Trait>Service` wrapper implementing
/// `cordis_core::Service` and `cordis_plugin_sdk::CordisServiceContract`.
#[proc_macro_attribute]
pub fn cordis_service(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as ServiceArgs);
    let tr = parse_macro_input!(item as ItemTrait);

    match expand_cordis_service(args, tr) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn extract_stream_rx_item_type(ty: &Type) -> Option<Type> {
    let Type::Path(tp) = ty else { return None };
    let seg = tp.path.segments.last()?;
    if seg.ident != "CordisStreamRx" {
        return None;
    }
    if let syn::PathArguments::AngleBracketed(args) = &seg.arguments {
        for arg in &args.args {
            if let syn::GenericArgument::Type(inner) = arg {
                return Some(inner.clone());
            }
        }
    }
    None
}

fn type_contains_stream_rx(ty: &Type) -> bool {
    match ty {
        Type::Path(tp) => tp.path.segments.iter().any(|seg| {
            if seg.ident == "CordisStreamRx" {
                return true;
            }
            if let syn::PathArguments::AngleBracketed(args) = &seg.arguments {
                return args.args.iter().any(|arg| {
                    matches!(arg, syn::GenericArgument::Type(inner) if type_contains_stream_rx(inner))
                });
            }
            false
        }),
        Type::Reference(tr) => type_contains_stream_rx(&tr.elem),
        Type::Slice(ts) => type_contains_stream_rx(&ts.elem),
        Type::Array(ta) => type_contains_stream_rx(&ta.elem),
        Type::Tuple(tt) => tt.elems.iter().any(type_contains_stream_rx),
        Type::Group(tg) => type_contains_stream_rx(&tg.elem),
        Type::Paren(tp) => type_contains_stream_rx(&tp.elem),
        _ => false,
    }
}

/// If `ty` is `CordisStreamRx<T>` or `PluginResult<CordisStreamRx<T>>` /
/// `Result<CordisStreamRx<T>, PluginError>`, returns `(is_plugin_result, T)`.
fn extract_stream_rx_return(ty: &Type) -> Option<(bool, Type)> {
    if let Some(item) = extract_stream_rx_item_type(ty) {
        return Some((false, item));
    }
    if is_plugin_result_type(ty) {
        let Type::Path(tp) = ty else { return None };
        let seg = tp.path.segments.last()?;
        if let syn::PathArguments::AngleBracketed(args) = &seg.arguments {
            if let Some(syn::GenericArgument::Type(ok_ty)) = args.args.first() {
                if let Some(item) = extract_stream_rx_item_type(ok_ty) {
                    return Some((true, item));
                }
            }
        }
    }
    None
}

fn is_plugin_result_type(ty: &Type) -> bool {
    let Type::Path(tp) = ty else {
        return false;
    };
    let Some(last) = tp.path.segments.last() else {
        return false;
    };
    let ident = last.ident.to_string();
    if ident == "PluginResult" {
        return true;
    }
    if ident == "Result"
        && let syn::PathArguments::AngleBracketed(args) = &last.arguments
        && args.args.len() == 2
        && let syn::GenericArgument::Type(Type::Path(err_tp)) = &args.args[1]
        && let Some(err_last) = err_tp.path.segments.last()
    {
        return err_last.ident == "PluginError";
    }
    false
}

fn rewrite_ref_lifetimes_to_cordis(ty: &Type) -> Type {
    let mut cloned = ty.clone();
    fn visit(t: &mut Type) {
        match t {
            Type::Reference(tr) => {
                if tr.lifetime.is_none()
                    || tr
                        .lifetime
                        .as_ref()
                        .is_some_and(|lt| lt.ident == "_")
                {
                    tr.lifetime = Some(syn::Lifetime::new(
                        "'__cordis",
                        proc_macro2::Span::call_site(),
                    ));
                }
                visit(&mut tr.elem);
            }
            Type::Path(tp) => {
                for seg in &mut tp.path.segments {
                    if let syn::PathArguments::AngleBracketed(ab) = &mut seg.arguments {
                        for arg in &mut ab.args {
                            match arg {
                                syn::GenericArgument::Type(inner) => visit(inner),
                                syn::GenericArgument::Lifetime(lt) if lt.ident == "_" => {
                                    *lt = syn::Lifetime::new(
                                        "'__cordis",
                                        proc_macro2::Span::call_site(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Type::Slice(ts) => visit(&mut ts.elem),
            Type::Tuple(tt) => {
                for elem in &mut tt.elems {
                    visit(elem);
                }
            }
            Type::Array(ta) => visit(&mut ta.elem),
            Type::Paren(tp) => visit(&mut tp.elem),
            Type::Group(tg) => visit(&mut tg.elem),
            _ => {}
        }
    }
    visit(&mut cloned);
    cloned
}

fn reject_unsupported_pointer_sized_ints(ty: &Type, allow_top_level: bool) -> syn::Result<()> {
    match ty {
        Type::Path(tp) if tp.qself.is_none() => {
            if let Some(seg) = tp.path.segments.last() {
                if seg.ident == "usize" || seg.ident == "isize" {
                    if !allow_top_level {
                        return Err(syn::Error::new_spanned(
                            ty,
                            "`#[cordis_service]` does not support `usize`/`isize` in multi-parameter signatures or composite portable types (`Vec`, `Option`, `Result`, tuples) because pointer width differs between 32-bit Wasm and 64-bit native hosts; use fixed-width `u64`/`i64` instead",
                        ));
                    }
                    return Ok(());
                }
                if let syn::PathArguments::AngleBracketed(args) = &seg.arguments {
                    for arg in &args.args {
                        if let syn::GenericArgument::Type(inner_ty) = arg {
                            reject_unsupported_pointer_sized_ints(inner_ty, false)?;
                        }
                    }
                }
            }
            Ok(())
        }
        Type::Reference(r) => match &*r.elem {
            Type::Slice(s) => reject_unsupported_pointer_sized_ints(&s.elem, false),
            inner => reject_unsupported_pointer_sized_ints(inner, allow_top_level),
        },
        Type::Slice(s) => reject_unsupported_pointer_sized_ints(&s.elem, false),
        Type::Tuple(t) => {
            for elem in &t.elems {
                reject_unsupported_pointer_sized_ints(elem, false)?;
            }
            Ok(())
        }
        Type::Array(a) => reject_unsupported_pointer_sized_ints(&a.elem, false),
        Type::Group(g) => reject_unsupported_pointer_sized_ints(&g.elem, allow_top_level),
        Type::Paren(p) => reject_unsupported_pointer_sized_ints(&p.elem, allow_top_level),
        _ => Ok(()),
    }
}

fn expand_cordis_service(
    args: ServiceArgs,
    tr: ItemTrait,
) -> syn::Result<proc_macro2::TokenStream> {
    if !tr.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &tr.generics,
            "`#[cordis_service]` does not support generic traits",
        ));
    }
    let vis = &tr.vis;
    let trait_ident = &tr.ident;
    let service_ident = args
        .service_struct
        .unwrap_or_else(|| format_ident!("{}Service", trait_ident));
    let erased_trait_ident = format_ident!("__CordisErased{}", trait_ident);
    let provider_state_ident = format_ident!("__CordisProviderState{}", trait_ident);
    let vtable_ident = format_ident!("__CordisVtable{}", trait_ident);
    let raw_endpoint_ident = format_ident!("__CordisRawEndpoint{}", trait_ident);
    let ffi_client_ident = format_ident!("__CordisFfiClient{}", trait_ident);
    let portable_client_ident = format_ident!("__CordisPortableClient{}", trait_ident);
    let trait_name_raw = trait_ident.to_string();
    let trait_name_clean = trait_name_raw.strip_prefix("r#").unwrap_or(&trait_name_raw);
    let vtable_static_ident = format_ident!(
        "__CORDIS_VTABLE_{}",
        trait_name_clean.to_uppercase()
    );
    let service_name = args.name.value();
    let is_portable = args.portable;
    let portable_codec_mask = if is_portable {
        quote! { ::cordis_plugin_sdk::__private::cordis_plugin_abi::c_abi_v1::CODEC_MASK_ALL_RUST }
    } else {
        quote! { 0u8 }
    };
    let core_service_impl = if cfg!(feature = "host-static") {
        quote! {
            impl ::cordis_plugin_sdk::__private::cordis_core::Service for #service_ident {
                const NAME: &'static str = #service_name;
            }
        }
    } else {
        quote! {}
    };
    let into_portable_endpoint_body = if is_portable {
        quote! {
            struct __CordisPortableState {
                svc: #service_ident,
                host_perm: ::core::option::Option<
                    ::cordis_plugin_sdk::permissions::OwnedHostPermissionCheck,
                >,
            }

            extern "C" fn __cordis_portable_dispatch(
                state: *mut ::core::ffi::c_void,
                codec: u8,
                method_ptr: *const u8,
                method_len: usize,
                payload_ptr: *const u8,
                payload_len: usize,
            ) -> ::cordis_plugin_sdk::__private::stabby::future::DynFuture<
                'static,
                ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::AbiBytesResult,
            > {
                use ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::{
                    AbiBytesResult, into_bytes_future,
                };
                match ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                    if state.is_null() {
                        return into_bytes_future(async {
                            AbiBytesResult::Err {
                                code: "cordis/portable-dispatch".to_owned().into(),
                                message: "null portable service state".to_owned().into(),
                            }
                        });
                    }
                    let Some(wire_codec) = ::cordis_plugin_sdk::WireCodec::from_abi_tag(codec) else {
                        return into_bytes_future(async move {
                            AbiBytesResult::Err {
                                code: "cordis/codec-unsupported".to_owned().into(),
                                message: ::std::format!("unsupported portable codec tag: {codec}").into(),
                            }
                        });
                    };
                    if method_len > isize::MAX as usize || (method_len > 0 && method_ptr.is_null()) {
                        return into_bytes_future(async {
                            AbiBytesResult::Err {
                                code: "cordis/invalid-slice".to_owned().into(),
                                message: "invalid portable method slice".to_owned().into(),
                            }
                        });
                    }
                    if payload_len > isize::MAX as usize || (payload_len > 0 && payload_ptr.is_null()) {
                        return into_bytes_future(async {
                            AbiBytesResult::Err {
                                code: "cordis/invalid-slice".to_owned().into(),
                                message: "invalid portable payload slice".to_owned().into(),
                            }
                        });
                    }
                    if payload_len > ::cordis_plugin_sdk::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES {
                        return into_bytes_future(async move {
                            AbiBytesResult::Err {
                                code: "cordis/payload-too-large".to_owned().into(),
                                message: ::std::format!(
                                    "portable payload of {payload_len} bytes exceeds limit of {} bytes",
                                    ::cordis_plugin_sdk::portable_codec::MAX_PORTABLE_PAYLOAD_BYTES
                                )
                                .into(),
                            }
                        });
                    }
                    let method_bytes = if method_len == 0 {
                        &[][..]
                    } else {
                        unsafe { ::core::slice::from_raw_parts(method_ptr, method_len) }
                    };
                    let Ok(method_str) = ::core::str::from_utf8(method_bytes) else {
                        return into_bytes_future(async {
                            AbiBytesResult::Err {
                                code: "cordis/invalid-utf8".to_owned().into(),
                                message: "portable method name is not valid UTF-8".to_owned().into(),
                            }
                        });
                    };
                    let method = method_str.to_owned();
                    let payload = if payload_len == 0 {
                        ::std::vec::Vec::new()
                    } else {
                        unsafe { ::core::slice::from_raw_parts(payload_ptr, payload_len) }.to_vec()
                    };
                    let state_ref = unsafe { &*(state as *const __CordisPortableState) };
                    let svc = state_ref.svc.clone();
                    let call_perm = state_ref
                        .host_perm
                        .as_ref()
                        .and_then(::cordis_plugin_sdk::permissions::OwnedHostPermissionCheck::clone_owned);
                    let caught = ::cordis_plugin_sdk::__private::CatchPanicFuture::new(async move {
                        let _perm_guard = call_perm;
                        let run = svc.dispatch_portable(&method, wire_codec, &payload);
                        if let ::core::option::Option::Some(ref perm) = _perm_guard {
                            ::cordis_plugin_sdk::permissions::with_host_permission_check(
                                perm.raw(),
                                run,
                            )
                            .await
                        } else {
                            run.await
                        }
                    });
                    into_bytes_future(async move {
                        match caught.await {
                            ::core::result::Result::Ok(::core::result::Result::Ok(out_bytes)) => {
                                AbiBytesResult::Ok {
                                    codec,
                                    payload: out_bytes.into_abi_owned_bytes(),
                                }
                            }
                            ::core::result::Result::Ok(::core::result::Result::Err(err)) => {
                                AbiBytesResult::Err {
                                    code: err
                                        .code
                                        .unwrap_or_else(|| "cordis/portable-error".to_owned())
                                        .into(),
                                    message: err.message.into(),
                                }
                            }
                            ::core::result::Result::Err(diag) => AbiBytesResult::Panicked {
                                diagnostic: diag.into(),
                            },
                        }
                    })
                })) {
                    ::core::result::Result::Ok(fut) => fut,
                    ::core::result::Result::Err(payload) => {
                        let diag = ::cordis_plugin_sdk::__private::normalize_and_drop_panic(payload);
                        into_bytes_future(async move {
                            AbiBytesResult::Panicked {
                                diagnostic: diag.into(),
                            }
                        })
                    }
                }
            }

            extern "C" fn __cordis_portable_drop(state: *mut ::core::ffi::c_void) {
                if let ::core::result::Result::Err(payload) =
                    ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                        if !state.is_null() {
                            unsafe {
                                drop(::std::boxed::Box::from_raw(state as *mut __CordisPortableState));
                            }
                        }
                    }))
                {
                    ::cordis_plugin_sdk::__private::drop_panic_payload(payload);
                }
            }

            let raw = ::std::boxed::Box::into_raw(::std::boxed::Box::new(__CordisPortableState {
                svc: self,
                host_perm: ::cordis_plugin_sdk::permissions::OwnedHostPermissionCheck::capture_current(),
            })) as *mut ::core::ffi::c_void;
            ::core::option::Option::Some((raw, __cordis_portable_dispatch, __cordis_portable_drop))
        }
    } else {
        quote! {
            let _ = self;
            ::core::option::Option::None
        }
    };

    let mut clean_trait = tr.clone();
    let mut erased_methods = Vec::new();
    let mut blanket_impl_methods = Vec::new();
    let mut wrapper_methods = Vec::new();
    let mut vtable_fields = Vec::new();
    let mut vtable_inits = Vec::new();
    let mut trampoline_fns = Vec::new();
    let mut ffi_client_methods = Vec::new();
    let mut portable_client_methods = Vec::new();
    let mut portable_dispatch_arms = Vec::new();
    let mut service_report_methods: Vec<(String, proc_macro2::TokenStream)> = Vec::new();

    for item in &mut clean_trait.items {
        let TraitItem::Fn(method) = item else {
            return Err(syn::Error::new_spanned(
                item,
                "`#[cordis_service]` traits may only contain methods",
            ));
        };
        if !method.sig.generics.params.is_empty() {
            return Err(syn::Error::new_spanned(
                &method.sig.generics,
                "`#[cordis_service]` methods cannot have generic type or lifetime parameters",
            ));
        }

        let method_ident = &method.sig.ident;
        let trampoline_ident = format_ident!("__cordis_trampoline_{}", method_ident);
        let is_async = method.sig.asyncness.is_some();

        let mut arg_pats = Vec::new();
        let mut arg_decls = Vec::new();
        let mut async_arg_decls = Vec::new();
        let mut ffi_param_decls = Vec::new();
        let mut ffi_caller_prep = Vec::new();
        let mut ffi_caller_args = Vec::new();
        let mut ffi_callee_take_slots = Vec::new();
        let mut ffi_callee_reconstruct = Vec::new();
        let mut ffi_callee_borrows = Vec::new();
        let mut portable_owned_tys = Vec::new();
        let mut portable_encode_exprs = Vec::new();
        let mut portable_call_args = Vec::new();
        let mut method_report_fields: Vec<(String, proc_macro2::TokenStream)> = Vec::new();
        let mut saw_receiver = false;

        for (idx, input) in method.sig.inputs.iter().enumerate() {
            match input {
                FnArg::Receiver(recv) => {
                    if recv.mutability.is_some() || recv.reference.is_none() {
                        return Err(syn::Error::new_spanned(
                            recv,
                            "`#[cordis_service]` methods must take `&self`",
                        ));
                    }
                    saw_receiver = true;
                }
                FnArg::Typed(pat_ty) => {
                    let arg_name = match &*pat_ty.pat {
                        Pat::Ident(pat_ident) => pat_ident.ident.clone(),
                        _ => format_ident!("__cordis_arg_{}", idx),
                    };
                    let ty = &*pat_ty.ty;
                    let async_ty = rewrite_ref_lifetimes_to_cordis(ty);
                    arg_pats.push(arg_name.clone());
                    arg_decls.push(quote! { #arg_name: #ty });
                    async_arg_decls.push(quote! { #arg_name: #async_ty });

                    let arg_report_key = format!("arg{}", arg_pats.len() - 1);

                    let ptr_ident = format_ident!("__cordis_ptr_{}", arg_name);
                    let len_ident = format_ident!("__cordis_len_{}", arg_name);
                    let slot_ident = format_ident!("__cordis_slot_{}", arg_name);

                    // Zero-serialization parameter lowering:
                    // - `&str` -> (*const u8, usize)
                    // - `&[T]` -> (*const T, usize)
                    // - `&T` -> *const T
                    // - owned `T` -> *mut MaybeUninit<T::Abi>
                    if type_contains_stream_rx(ty) {
                        return Err(syn::Error::new_spanned(
                            ty,
                            "`CordisStreamRx<T>` is only supported as a `#[cordis_service]` async method return type, not in parameter position",
                        ));
                    }
                    if let Type::Reference(type_ref) = ty
                        && type_ref.mutability.is_some()
                    {
                        return Err(syn::Error::new_spanned(
                            type_ref,
                            "`#[cordis_service]` methods do not support `&mut` parameters; pass owned values or `&T` instead",
                        ));
                    }
                    let mut handled_ref = false;
                    if let Type::Reference(type_ref) = ty
                        && type_ref.mutability.is_none()
                    {
                        match &*type_ref.elem {
                                Type::Path(tp) if tp.path.is_ident("str") => {
                                    ffi_param_decls.push(quote! { #ptr_ident: *const u8, #len_ident: usize });
                                    ffi_caller_args.push(quote! { #arg_name.as_ptr(), #arg_name.len() });
                                    ffi_callee_reconstruct.push(quote! {
                                        let #arg_name: &str = if #len_ident == 0 {
                                            ""
                                        } else if #ptr_ident.is_null() || #len_ident > isize::MAX as usize {
                                            return ::core::result::Result::Err("invalid FFI string slice pointer/length");
                                        } else {
                                            let __bytes = unsafe {
                                                ::core::slice::from_raw_parts(#ptr_ident, #len_ident)
                                            };
                                            match ::core::str::from_utf8(__bytes) {
                                                ::core::result::Result::Ok(s) => s,
                                                ::core::result::Result::Err(_) => {
                                                    return ::core::result::Result::Err("invalid UTF-8 in FFI string argument");
                                                }
                                            }
                                        };
                                    });
                                    portable_owned_tys.push(quote! { ::std::string::String });
                                    portable_encode_exprs.push(quote! { #arg_name.to_owned() });
                                    method_report_fields.push((
                                        arg_report_key.clone(),
                                        quote! { &::cordis_plugin_sdk::abi_report::BORROWED_STR },
                                    ));
                                    portable_call_args.push(quote! { #arg_name.as_str() });
                                    handled_ref = true;
                                }
                                Type::Slice(slice) => {
                                    let elem_ty = &slice.elem;
                                    let is_u8 = matches!(
                                        elem_ty.as_ref(),
                                        Type::Path(p) if p.qself.is_none() && p.path.is_ident("u8")
                                    );
                                    if is_u8 {
                                        ffi_param_decls.push(quote! { #ptr_ident: *const u8, #len_ident: usize });
                                        ffi_caller_args.push(quote! { #arg_name.as_ptr(), #arg_name.len() });
                                        ffi_callee_reconstruct.push(quote! {
                                            let #arg_name: &[u8] = if #len_ident == 0 {
                                                &[]
                                            } else if #ptr_ident.is_null()
                                                || !#ptr_ident.is_aligned()
                                                || #len_ident > isize::MAX as usize
                                            {
                                                return ::core::result::Result::Err("invalid FFI byte slice pointer/length");
                                            } else {
                                                unsafe { ::core::slice::from_raw_parts(#ptr_ident, #len_ident) }
                                            };
                                        });
                                        method_report_fields.push((
                                            arg_report_key.clone(),
                                            quote! { &::cordis_plugin_sdk::abi_report::BORROWED_BYTES },
                                        ));
                                    } else {
                                        let vec_ty = quote! { ::std::vec::Vec<#elem_ty> };
                                        let owned_ident = format_ident!("__cordis_owned_{}", arg_name);
                                        ffi_param_decls.push(quote! {
                                            #slot_ident: *mut ::core::mem::MaybeUninit<<#vec_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi>
                                        });
                                        ffi_caller_prep.push(quote! {
                                            let mut #slot_ident = ::cordis_plugin_sdk::__private::FfiArgSlot::new(
                                                <#vec_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(#arg_name.to_vec())
                                            );
                                        });
                                        ffi_caller_args.push(quote! { #slot_ident.take_ptr() });
                                        let abi_local_ident = format_ident!("__cordis_abi_{}", arg_name);
                                        ffi_callee_take_slots.push(quote! {
                                            let #abi_local_ident = if !#slot_ident.is_null() && #slot_ident.is_aligned() {
                                                ::core::option::Option::Some(unsafe { ::core::ptr::read(#slot_ident).assume_init() })
                                            } else {
                                                ::core::option::Option::None
                                            };
                                        });
                                        ffi_callee_reconstruct.push(quote! {
                                            let ::core::option::Option::Some(__cordis_abi_val) = #abi_local_ident else {
                                                return ::core::result::Result::Err("invalid FFI slice slot pointer");
                                            };
                                            let #owned_ident: #vec_ty = <#vec_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(__cordis_abi_val);
                                        });
                                        ffi_callee_borrows.push(quote! {
                                            let #arg_name: &[#elem_ty] = #owned_ident.as_slice();
                                        });
                                        method_report_fields.push((
                                            arg_report_key.clone(),
                                            quote! { <#vec_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT },
                                        ));
                                    }
                                    portable_owned_tys.push(quote! { ::std::vec::Vec<#elem_ty> });
                                    portable_encode_exprs.push(quote! { #arg_name.to_vec() });
                                    portable_call_args.push(quote! { #arg_name.as_slice() });
                                    handled_ref = true;
                                }
                                inner_ty => {
                                    let owned_ident = format_ident!("__cordis_owned_{}", arg_name);
                                    ffi_param_decls.push(quote! {
                                        #slot_ident: *mut ::core::mem::MaybeUninit<<#inner_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi>
                                    });
                                    ffi_caller_prep.push(quote! {
                                        let mut #slot_ident = ::cordis_plugin_sdk::__private::FfiArgSlot::new(
                                            <#inner_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi((*#arg_name).clone())
                                        );
                                    });
                                    ffi_caller_args.push(quote! { #slot_ident.take_ptr() });
                                    let abi_local_ident = format_ident!("__cordis_abi_{}", arg_name);
                                    ffi_callee_take_slots.push(quote! {
                                        let #abi_local_ident = if !#slot_ident.is_null() && #slot_ident.is_aligned() {
                                            ::core::option::Option::Some(unsafe { ::core::ptr::read(#slot_ident).assume_init() })
                                        } else {
                                            ::core::option::Option::None
                                        };
                                    });
                                    ffi_callee_reconstruct.push(quote! {
                                        let ::core::option::Option::Some(__cordis_abi_val) = #abi_local_ident else {
                                            return ::core::result::Result::Err("invalid FFI reference slot pointer");
                                        };
                                        let #owned_ident: #inner_ty = <#inner_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(__cordis_abi_val);
                                    });
                                    ffi_callee_borrows.push(quote! {
                                        let #arg_name: &#inner_ty = &#owned_ident;
                                    });
                                    portable_owned_tys.push(quote! { #inner_ty });
                                    portable_encode_exprs.push(quote! { (*#arg_name).clone() });
                                    method_report_fields.push((
                                        arg_report_key.clone(),
                                        quote! { <#inner_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT },
                                    ));
                                    portable_call_args.push(quote! { &#arg_name });
                                    handled_ref = true;
                                }
                        }
                    }

                    if !handled_ref {
                        ffi_param_decls.push(quote! {
                            #slot_ident: *mut ::core::mem::MaybeUninit<<#ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi>
                        });
                        ffi_caller_prep.push(quote! {
                            let mut #slot_ident = ::cordis_plugin_sdk::__private::FfiArgSlot::new(
                                <#ty as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(#arg_name)
                            );
                        });
                        ffi_caller_args.push(quote! { #slot_ident.take_ptr() });
                        let abi_local_ident = format_ident!("__cordis_abi_{}", arg_name);
                        ffi_callee_take_slots.push(quote! {
                            let #abi_local_ident = if !#slot_ident.is_null() && #slot_ident.is_aligned() {
                                ::core::option::Option::Some(unsafe { (*#slot_ident).assume_init_read() })
                            } else {
                                ::core::option::Option::None
                            };
                        });
                        ffi_callee_reconstruct.push(quote! {
                            let ::core::option::Option::Some(__cordis_abi_val) = #abi_local_ident else {
                                return ::core::result::Result::Err("invalid FFI owned argument slot");
                            };
                            let #arg_name: #ty = <#ty as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(__cordis_abi_val);
                        });
                        method_report_fields.push((
                            arg_report_key,
                            quote! { <#ty as ::cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT },
                        ));
                        portable_owned_tys.push(quote! { #ty });
                        portable_encode_exprs.push(quote! { #arg_name });
                        portable_call_args.push(quote! { #arg_name });
                    }
                }
            }
        }

        if !saw_receiver {
            return Err(syn::Error::new_spanned(
                &method.sig,
                "`#[cordis_service]` methods must take `&self`",
            ));
        }

        let ret_ty = match &method.sig.output {
            ReturnType::Default => quote! { () },
            ReturnType::Type(_, ty) => quote! { #ty },
        };
        method_report_fields.push((
            "ret".to_owned(),
            quote! { <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT },
        ));
        let method_sig_label = if is_async {
            format!("async::{}", method_ident)
        } else {
            format!("sync::{}", method_ident)
        };
        let method_report_chain = build_field_report_chain(&method_report_fields);
        service_report_methods.push((
            method_sig_label.clone(),
            quote! {
                &const {
                    ::cordis_plugin_sdk::abi_report::struct_report(
                        #method_sig_label,
                        "cordis.service.method",
                        #method_report_chain,
                    )
                }
            },
        ));

        let method_docs: Vec<_> = method
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("doc"))
            .collect();

        let allow_top_level_ptr_int = portable_owned_tys.len() <= 1;
        for input in &method.sig.inputs {
            if let FnArg::Typed(pat_ty) = input {
                reject_unsupported_pointer_sized_ints(&pat_ty.ty, allow_top_level_ptr_int)?;
            }
        }
        if let ReturnType::Type(_, ret_type) = &method.sig.output {
            if !is_async && type_contains_stream_rx(ret_type) {
                return Err(syn::Error::new_spanned(
                    ret_type,
                    "`CordisStreamRx<T>` is only supported as the return type of `async fn` `#[cordis_service]` methods",
                ));
            }
            reject_unsupported_pointer_sized_ints(ret_type, true)?;
        }

        let method_name_str = method_ident.to_string();
        if portable_owned_tys.len() > 8 {
            return Err(syn::Error::new_spanned(
                &method.sig,
                format!(
                    "#[cordis_service] method `{method_ident}` has {} parameters, exceeding the maximum of 8 supported by CordisPortableCodec tuple encoding; group parameters into a #[cordis_data] struct instead",
                    portable_owned_tys.len()
                ),
            ));
        }
        let (portable_encode_args, portable_decode_args) = match portable_owned_tys.len() {
            0 => (
                quote! { <() as ::cordis_plugin_sdk::CordisPortableCodec>::encode_wire(&(), __codec) },
                quote! {
                    <() as ::cordis_plugin_sdk::CordisPortableCodec>::decode_wire(
                        __cordis_codec,
                        __cordis_args_bytes,
                    )?;
                },
            ),
            1 => {
                let ty0 = &portable_owned_tys[0];
                let enc0 = &portable_encode_exprs[0];
                let pat0 = &arg_pats[0];
                (
                    quote! { <#ty0 as ::cordis_plugin_sdk::CordisPortableCodec>::encode_wire(&(#enc0), __codec) },
                    quote! {
                        let #pat0: #ty0 = <#ty0 as ::cordis_plugin_sdk::CordisPortableCodec>::decode_wire(__cordis_codec, __cordis_args_bytes)?;
                    },
                )
            }
            _ => {
                let tys = &portable_owned_tys;
                let encs = &portable_encode_exprs;
                let pats = &arg_pats;
                (
                    quote! { <(#(#tys),*) as ::cordis_plugin_sdk::CordisPortableCodec>::encode_wire(&(#(#encs),*), __codec) },
                    quote! {
                        let (#(#pats),*): (#(#tys),*) = <(#(#tys),*) as ::cordis_plugin_sdk::CordisPortableCodec>::decode_wire(__cordis_codec, __cordis_args_bytes)?;
                    },
                )
            }
        };

        if is_async {
            // Rewrite user trait method to return `impl Future<Output = Ret> + Send`
            // so implementors can write ordinary `async fn` while guaranteeing `+ Send`.
            method.sig.asyncness = None;
            method.sig.output = syn::parse2(quote! {
                -> impl ::core::future::Future<Output = #ret_ty> + ::core::marker::Send
            })?;
            if let Some(block) = method.default.take() {
                method.default = Some(syn::parse2(quote! {
                    { async move #block }
                })?);
            }

            let parsed_ret = syn::parse2::<Type>(ret_ty.clone()).ok();
            let ret_is_plugin_result = parsed_ret.as_ref().is_some_and(is_plugin_result_type);
            let stream_rx_ret = parsed_ret.as_ref().and_then(extract_stream_rx_return);
            if let Some((is_res, stream_item_ty)) = stream_rx_ret {
                if is_res {
                    portable_client_methods.push(quote! {
                        fn #method_ident<'__cordis>(
                            &'__cordis self,
                            #(#async_arg_decls),*
                        ) -> ::cordis_plugin_sdk::BoxFuture<'__cordis, #ret_ty> {
                            let __codec = self.transport.codec();
                            let __encoded = #portable_encode_args;
                            ::std::boxed::Box::pin(async move {
                                let __payload = __encoded?;
                                let __resp = self.transport.invoke(#method_name_str, __payload).await?;
                                let __wire_res = <::cordis_plugin_sdk::PluginResult<::cordis_plugin_sdk::CordisStreamWireHandle> as ::cordis_plugin_sdk::CordisPortableCodec>::decode_wire_aligned(__codec, __resp)?;
                                match __wire_res {
                                    ::core::result::Result::Ok(__wire) => {
                                        ::cordis_plugin_sdk::CordisStreamRx::<#stream_item_ty>::from_wire_handle(
                                            self.transport.stream_context(),
                                            __wire,
                                        )
                                    }
                                    ::core::result::Result::Err(__e) => ::core::result::Result::Err(__e),
                                }
                            })
                        }
                    });
                    portable_dispatch_arms.push(quote! {
                        #method_name_str => {
                            #portable_decode_args
                            let __res: #ret_ty = self.inner.#method_ident(#(#portable_call_args),*).await;
                            let mut __guard = ::core::option::Option::None;
                            let __wire: ::cordis_plugin_sdk::PluginResult<::cordis_plugin_sdk::CordisStreamWireHandle> = match __res {
                                ::core::result::Result::Ok(__rx) => match __rx.into_wire_handle_guarded(__cordis_codec) {
                                    ::core::result::Result::Ok((__h, __g)) => {
                                        __guard = ::core::option::Option::Some(__g);
                                        ::core::result::Result::Ok(__h)
                                    }
                                    ::core::result::Result::Err(__e) => ::core::result::Result::Err(__e),
                                },
                                ::core::result::Result::Err(__e) => ::core::result::Result::Err(__e),
                            };
                            let __encoded = <::cordis_plugin_sdk::PluginResult<::cordis_plugin_sdk::CordisStreamWireHandle> as ::cordis_plugin_sdk::CordisPortableCodec>::encode_wire(&__wire, __cordis_codec)?;
                            if let ::core::option::Option::Some(__g) = __guard.take() {
                                __g.disarm();
                            }
                            ::core::result::Result::Ok(__encoded)
                        }
                    });
                } else {
                    portable_client_methods.push(quote! {
                        fn #method_ident<'__cordis>(
                            &'__cordis self,
                            #(#async_arg_decls),*
                        ) -> ::cordis_plugin_sdk::BoxFuture<'__cordis, #ret_ty> {
                            let __codec = self.transport.codec();
                            let __encoded = #portable_encode_args;
                            ::std::boxed::Box::pin(async move {
                                let __payload = __encoded.expect("cordis portable arg encode failed");
                                let __resp = self.transport.invoke(#method_name_str, __payload).await
                                    .expect("cordis portable transport invoke failed");
                                let __wire = <::cordis_plugin_sdk::CordisStreamWireHandle as ::cordis_plugin_sdk::CordisPortableCodec>::decode_wire_aligned(__codec, __resp)
                                    .expect("cordis portable stream handle decode failed");
                                ::cordis_plugin_sdk::CordisStreamRx::<#stream_item_ty>::from_wire_handle(
                                    self.transport.stream_context(),
                                    __wire,
                                )
                                .expect("cordis portable stream bind failed")
                            })
                        }
                    });
                    portable_dispatch_arms.push(quote! {
                        #method_name_str => {
                            #portable_decode_args
                            let __res: #ret_ty = self.inner.#method_ident(#(#portable_call_args),*).await;
                            let (__wire, __guard) = __res.into_wire_handle_guarded(__cordis_codec)?;
                            let __encoded = <::cordis_plugin_sdk::CordisStreamWireHandle as ::cordis_plugin_sdk::CordisPortableCodec>::encode_wire(&__wire, __cordis_codec)?;
                            __guard.disarm();
                            ::core::result::Result::Ok(__encoded)
                        }
                    });
                }
            } else {
                if ret_is_plugin_result {
                    portable_client_methods.push(quote! {
                        fn #method_ident<'__cordis>(
                            &'__cordis self,
                            #(#async_arg_decls),*
                        ) -> ::cordis_plugin_sdk::BoxFuture<'__cordis, #ret_ty> {
                            let __codec = self.transport.codec();
                            let __encoded = #portable_encode_args;
                            ::std::boxed::Box::pin(async move {
                                let __payload = __encoded?;
                                let __resp = self.transport.invoke(#method_name_str, __payload).await?;
                                <#ret_ty as ::cordis_plugin_sdk::CordisPortableCodec>::decode_wire_aligned(__codec, __resp)?
                            })
                        }
                    });
                } else {
                    portable_client_methods.push(quote! {
                        fn #method_ident<'__cordis>(
                            &'__cordis self,
                            #(#async_arg_decls),*
                        ) -> ::cordis_plugin_sdk::BoxFuture<'__cordis, #ret_ty> {
                            let __codec = self.transport.codec();
                            let __encoded = #portable_encode_args;
                            ::std::boxed::Box::pin(async move {
                                let __payload = __encoded.expect("cordis portable arg encode failed");
                                let __resp = self.transport.invoke(#method_name_str, __payload).await
                                    .expect("cordis portable transport invoke failed");
                                <#ret_ty as ::cordis_plugin_sdk::CordisPortableCodec>::decode_wire_aligned(__codec, __resp)
                                    .expect("cordis portable response decode failed")
                            })
                        }
                    });
                }
                portable_dispatch_arms.push(quote! {
                    #method_name_str => {
                        #portable_decode_args
                        let __res: #ret_ty = self.inner.#method_ident(#(#portable_call_args),*).await;
                        <#ret_ty as ::cordis_plugin_sdk::CordisPortableCodec>::encode_wire(&__res, __cordis_codec)
                    }
                });
            }

            erased_methods.push(quote! {
                fn #method_ident<'__cordis>(
                    &'__cordis self,
                    #(#async_arg_decls),*
                ) -> ::cordis_plugin_sdk::BoxFuture<'__cordis, #ret_ty>;
            });

            blanket_impl_methods.push(quote! {
                fn #method_ident<'__cordis>(
                    &'__cordis self,
                    #(#async_arg_decls),*
                ) -> ::cordis_plugin_sdk::BoxFuture<'__cordis, #ret_ty> {
                    ::std::boxed::Box::pin(<Self as #trait_ident>::#method_ident(self, #(#arg_pats),*))
                }
            });

            wrapper_methods.push(quote! {
                #(#method_docs)*
                pub async fn #method_ident(&self, #(#arg_decls),*) -> #ret_ty {
                    self.inner.#method_ident(#(#arg_pats),*).await
                }
            });

            vtable_fields.push(quote! {
                #method_ident: extern "C" fn(
                    *mut ::core::ffi::c_void,
                    #(#ffi_param_decls),*
                ) -> ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::FfiFuture<
                    ::cordis_plugin_sdk::AbiResult<
                        <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi,
                        ::cordis_plugin_sdk::AbiOwnedString,
                    >
                >
            });
            vtable_inits.push(quote! { #method_ident: #trampoline_ident });
            trampoline_fns.push(quote! {
                extern "C" fn #trampoline_ident(
                    __cordis_data: *mut ::core::ffi::c_void,
                    #(#ffi_param_decls),*
                ) -> ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::FfiFuture<
                    ::cordis_plugin_sdk::AbiResult<
                        <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi,
                        ::cordis_plugin_sdk::AbiOwnedString,
                    >
                > {
                    let __setup = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(
                        || -> ::core::result::Result<
                            ::cordis_plugin_sdk::BoxFuture<
                                'static,
                                ::cordis_plugin_sdk::AbiResult<
                                    <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi,
                                    ::cordis_plugin_sdk::AbiOwnedString,
                                >,
                            >,
                            &'static str,
                        > {
                            #(#ffi_callee_take_slots)*
                            if __cordis_data.is_null() {
                                return ::core::result::Result::Err("null service endpoint data");
                            }
                            let __cordis_state = ::std::sync::Arc::clone(unsafe {
                                &*(__cordis_data as *const ::std::sync::Arc<#provider_state_ident>)
                            });
                            #(#ffi_callee_reconstruct)*
                            let __cordis_mapped: ::cordis_plugin_sdk::BoxFuture<
                                '_,
                                ::cordis_plugin_sdk::AbiResult<
                                    <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi,
                                    ::cordis_plugin_sdk::AbiOwnedString,
                                >,
                            > = ::std::boxed::Box::pin(async move {
                                let __cordis_caught = ::cordis_plugin_sdk::__private::CatchPanicFuture::new(async move {
                                    let __cordis_perm = __cordis_state.host_perm.as_ref().map(|__p| __p.raw());
                                    let __cordis_work = async {
                                        #(#ffi_callee_borrows)*
                                        let __cordis_fut: ::cordis_plugin_sdk::BoxFuture<'_, #ret_ty> =
                                            __cordis_state.inner.#method_ident(#(#arg_pats),*);
                                        let __val = __cordis_fut.await;
                                        <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(__val)
                                    };
                                    if let ::core::option::Option::Some(__perm) = __cordis_perm {
                                        ::cordis_plugin_sdk::permissions::with_host_permission_check(
                                            __perm,
                                            __cordis_work,
                                        )
                                        .await
                                    } else {
                                        __cordis_work.await
                                    }
                                });
                                match __cordis_caught.await {
                                    ::core::result::Result::Ok(__abi_val) => {
                                        ::cordis_plugin_sdk::AbiResult::Ok(__abi_val)
                                    }
                                    ::core::result::Result::Err(__diag) => {
                                        ::cordis_plugin_sdk::AbiResult::Err(
                                            <::std::string::String as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(
                                                ::std::format!("__cordis_panic__:{__diag}"),
                                            )
                                        )
                                    }
                                }
                            });
                            // SAFETY: The caller's `async fn` holds all borrowed
                            // references alive across the `.await` of this `FfiFuture`.
                            let __cordis_static_fut: ::cordis_plugin_sdk::BoxFuture<
                                'static,
                                ::cordis_plugin_sdk::AbiResult<
                                    <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi,
                                    ::cordis_plugin_sdk::AbiOwnedString,
                                >,
                            > = unsafe { ::core::mem::transmute(__cordis_mapped) };
                            ::core::result::Result::Ok(__cordis_static_fut)
                        },
                    ));
                    match __setup {
                        ::core::result::Result::Ok(::core::result::Result::Ok(__fut)) => {
                            ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::FfiFuture::new(__fut)
                        }
                        ::core::result::Result::Ok(::core::result::Result::Err(__msg)) => {
                            ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::FfiFuture::new(
                                ::std::boxed::Box::pin(async move {
                                    ::cordis_plugin_sdk::AbiResult::Err(
                                        <::std::string::String as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(
                                            ::std::string::String::from(__msg)
                                        )
                                    )
                                })
                            )
                        }
                        ::core::result::Result::Err(__payload) => {
                            let __diag = ::cordis_plugin_sdk::__private::normalize_and_drop_panic(__payload);
                            ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::FfiFuture::new(
                                ::std::boxed::Box::pin(async move {
                                    ::cordis_plugin_sdk::AbiResult::Err(
                                        <::std::string::String as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(
                                            ::std::format!("__cordis_panic__:{__diag}"),
                                        )
                                    )
                                })
                            )
                        }
                    }
                }
            });
            let async_ffi_err_arm = if ret_is_plugin_result {
                quote! {
                    ::cordis_plugin_sdk::AbiResult::Err(__err) => {
                        let __raw = <::std::string::String as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(__err);
                        let (__code, __msg) = match __raw.strip_prefix("__cordis_panic__:") {
                            ::core::option::Option::Some(__diag) => ("cordis/service-panic", __diag),
                            ::core::option::Option::None => ("cordis/ffi-error", __raw.as_str()),
                        };
                        ::core::result::Result::Err(::cordis_plugin_sdk::PluginError::with_code(
                            __code,
                            ::std::format!(
                                "cordis native async service call `{}` failed across FFI boundary: {}",
                                #method_name_str,
                                __msg
                            ),
                        ))
                    }
                }
            } else {
                quote! {
                    ::cordis_plugin_sdk::AbiResult::Err(__err) => {
                        let __raw = <::std::string::String as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(__err);
                        let __msg = __raw
                            .strip_prefix("__cordis_panic__:")
                            .unwrap_or(__raw.as_str());
                        ::core::panic!(
                            "cordis native async service call `{}` failed across FFI boundary: {}",
                            #method_name_str,
                            __msg
                        )
                    }
                }
            };
            ffi_client_methods.push(quote! {
                fn #method_ident<'__cordis>(
                    &'__cordis self,
                    #(#async_arg_decls),*
                ) -> ::cordis_plugin_sdk::BoxFuture<'__cordis, #ret_ty> {
                    ::std::boxed::Box::pin(async move {
                        #(#ffi_caller_prep)*
                        let __cordis_ffi_fut = unsafe {
                            ((*self.vtable).#method_ident)(self.data, #(#ffi_caller_args),*)
                        };
                        match __cordis_ffi_fut.await {
                            ::cordis_plugin_sdk::AbiResult::Ok(__abi) => {
                                ::cordis_plugin_sdk::__private::with_stream_consumer_context(
                                    self.consumer_ctx.clone(),
                                    || <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(__abi),
                                )
                            }
                            #async_ffi_err_arm
                        }
                    })
                }
            });
        } else {
            let ret_is_plugin_result = syn::parse2::<Type>(ret_ty.clone()).ok().as_ref().is_some_and(is_plugin_result_type);
            if ret_is_plugin_result {
                portable_client_methods.push(quote! {
                    fn #method_ident(&self, #(#arg_decls),*) -> #ret_ty {
                        let __codec = self.transport.codec();
                        let __payload = (#portable_encode_args)?;
                        let __resp = self.transport.invoke_sync(#method_name_str, __payload)?;
                        <#ret_ty as ::cordis_plugin_sdk::CordisPortableCodec>::decode_wire_aligned(__codec, __resp)?
                    }
                });
            } else {
                portable_client_methods.push(quote! {
                    fn #method_ident(&self, #(#arg_decls),*) -> #ret_ty {
                        let __codec = self.transport.codec();
                        let __payload = (#portable_encode_args)
                            .expect("cordis portable arg encode failed");
                        let __resp = self.transport.invoke_sync(#method_name_str, __payload)
                            .expect("cordis portable transport invoke_sync failed");
                        <#ret_ty as ::cordis_plugin_sdk::CordisPortableCodec>::decode_wire_aligned(__codec, __resp)
                            .expect("cordis portable response decode failed")
                    }
                });
            }
            portable_dispatch_arms.push(quote! {
                #method_name_str => {
                    #portable_decode_args
                    let __res: #ret_ty = self.inner.#method_ident(#(#portable_call_args),*);
                    <#ret_ty as ::cordis_plugin_sdk::CordisPortableCodec>::encode_wire(&__res, __cordis_codec)
                }
            });

            erased_methods.push(quote! {
                fn #method_ident(&self, #(#arg_decls),*) -> #ret_ty;
            });

            blanket_impl_methods.push(quote! {
                fn #method_ident(&self, #(#arg_decls),*) -> #ret_ty {
                    <Self as #trait_ident>::#method_ident(self, #(#arg_pats),*)
                }
            });

            wrapper_methods.push(quote! {
                #(#method_docs)*
                pub fn #method_ident(&self, #(#arg_decls),*) -> #ret_ty {
                    self.inner.#method_ident(#(#arg_pats),*)
                }
            });

            vtable_fields.push(quote! {
                #method_ident: extern "C" fn(
                    *mut ::core::ffi::c_void,
                    #(#ffi_param_decls,)*
                    *mut ::core::mem::MaybeUninit<<#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi>,
                    *mut ::core::mem::MaybeUninit<::cordis_plugin_sdk::AbiOwnedString>
                ) -> u8
            });
            vtable_inits.push(quote! { #method_ident: #trampoline_ident });
            trampoline_fns.push(quote! {
                extern "C" fn #trampoline_ident(
                    __cordis_data: *mut ::core::ffi::c_void,
                    #(#ffi_param_decls,)*
                    __cordis_out: *mut ::core::mem::MaybeUninit<<#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi>,
                    __cordis_err_out: *mut ::core::mem::MaybeUninit<::cordis_plugin_sdk::AbiOwnedString>
                ) -> u8 {
                    let __res = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(
                        || -> ::core::result::Result<
                            <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi,
                            &'static str,
                        > {
                            #(#ffi_callee_take_slots)*
                            if __cordis_data.is_null()
                                || __cordis_out.is_null()
                                || !__cordis_out.is_aligned()
                            {
                                return ::core::result::Result::Err("invalid service endpoint or output slot");
                            }
                            let __cordis_state = unsafe {
                                &*(__cordis_data as *const ::std::sync::Arc<#provider_state_ident>)
                            };
                            let mut __cordis_res = ::core::option::Option::None;
                            {
                                #(#ffi_callee_reconstruct)*
                                #(#ffi_callee_borrows)*
                                __cordis_res = ::core::option::Option::Some(
                                    if let ::core::option::Option::Some(ref __perm) = __cordis_state.host_perm {
                                        ::cordis_plugin_sdk::permissions::with_host_permission_check_sync(
                                            __perm.raw(),
                                            || __cordis_state.inner.#method_ident(#(#arg_pats),*),
                                        )
                                    } else {
                                        __cordis_state.inner.#method_ident(#(#arg_pats),*)
                                    },
                                );
                            }
                            let __cordis_res = match __cordis_res {
                                ::core::option::Option::Some(__v) => __v,
                                ::core::option::Option::None => {
                                    return ::core::result::Result::Err("service call returned without a value");
                                }
                            };
                            ::core::result::Result::Ok(
                                <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(__cordis_res)
                            )
                        },
                    ));
                    match __res {
                        ::core::result::Result::Ok(::core::result::Result::Ok(__abi_out)) => {
                            unsafe {
                                (*__cordis_out).write(__abi_out);
                            }
                            0u8
                        }
                        ::core::result::Result::Ok(::core::result::Result::Err(__msg)) => {
                            if !__cordis_err_out.is_null() && __cordis_err_out.is_aligned() {
                                unsafe {
                                    (*__cordis_err_out).write(
                                        <::std::string::String as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(
                                            ::std::string::String::from(__msg),
                                        ),
                                    );
                                }
                            }
                            1u8
                        }
                        ::core::result::Result::Err(__payload) => {
                            let __diag = ::cordis_plugin_sdk::__private::normalize_and_drop_panic(__payload);
                            if !__cordis_err_out.is_null() && __cordis_err_out.is_aligned() {
                                unsafe {
                                    (*__cordis_err_out).write(
                                        <::std::string::String as ::cordis_plugin_sdk::CordisFfiTransfer>::into_abi(__diag),
                                    );
                                }
                            }
                            2u8
                        }
                    }
                }
            });
            let sync_ffi_err_handler = if ret_is_plugin_result {
                quote! {
                    let __code = if __status == 2u8 {
                        "cordis/service-panic"
                    } else {
                        "cordis/ffi-error"
                    };
                    return ::core::result::Result::Err(::cordis_plugin_sdk::PluginError::with_code(
                        __code,
                        ::std::format!(
                            "cordis native sync service call `{}` failed across FFI boundary: {}",
                            #method_name_str,
                            __msg
                        ),
                    ));
                }
            } else {
                quote! {
                    ::core::panic!(
                        "cordis native sync service call `{}` failed across FFI boundary (status {__status}): {}",
                        #method_name_str,
                        __msg
                    );
                }
            };
            ffi_client_methods.push(quote! {
                fn #method_ident(&self, #(#arg_decls),*) -> #ret_ty {
                    #(#ffi_caller_prep)*
                    let mut __cordis_out = ::core::mem::MaybeUninit::<
                        <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi
                    >::uninit();
                    let mut __cordis_err_out = ::core::mem::MaybeUninit::<
                        ::cordis_plugin_sdk::AbiOwnedString
                    >::uninit();
                    let __status = unsafe {
                        ((*self.vtable).#method_ident)(
                            self.data,
                            #(#ffi_caller_args,)*
                            &mut __cordis_out as *mut ::core::mem::MaybeUninit<
                                <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::Abi
                            >,
                            &mut __cordis_err_out as *mut ::core::mem::MaybeUninit<
                                ::cordis_plugin_sdk::AbiOwnedString
                            >
                        )
                    };
                    if __status != 0u8 {
                        let __msg = unsafe {
                            <::std::string::String as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(
                                __cordis_err_out.assume_init()
                            )
                        };
                        #sync_ffi_err_handler
                    }
                    unsafe {
                        <#ret_ty as ::cordis_plugin_sdk::CordisFfiTransfer>::from_abi(
                            __cordis_out.assume_init()
                        )
                    }
                }
            });
        }
    }

    let service_report_chain = build_field_report_chain(&service_report_methods);
    let service_doc = format!(
        "Type-erased Cordis service handle for `{trait_ident}` (`{service_name}`)."
    );

    Ok(quote! {
        #clean_trait

        #[doc(hidden)]
        trait #erased_trait_ident: ::core::marker::Send + ::core::marker::Sync + 'static {
            #(#erased_methods)*
        }

        impl<__T: #trait_ident + ::core::marker::Send + ::core::marker::Sync + 'static> #erased_trait_ident for __T {
            #(#blanket_impl_methods)*
        }

        #[cfg(not(target_arch = "wasm32"))]
        #[doc(hidden)]
        struct #provider_state_ident {
            inner: ::std::sync::Arc<dyn #erased_trait_ident>,
            host_perm: ::core::option::Option<
                ::cordis_plugin_sdk::permissions::OwnedHostPermissionCheck,
            >,
        }

        #[cfg(not(target_arch = "wasm32"))]
        #[doc(hidden)]
        #[repr(C)]
        struct #vtable_ident {
            #(#vtable_fields,)*
        }

        #[cfg(not(target_arch = "wasm32"))]
        #[doc(hidden)]
        #[repr(C)]
        struct #raw_endpoint_ident {
            data: *mut ::core::ffi::c_void,
            vtable: *const #vtable_ident,
            clone_data: extern "C" fn(*mut ::core::ffi::c_void) -> *mut ::core::ffi::c_void,
            drop_data: extern "C" fn(*mut ::core::ffi::c_void),
        }

        #[cfg(not(target_arch = "wasm32"))]
        #[doc(hidden)]
        struct #ffi_client_ident {
            data: *mut ::core::ffi::c_void,
            vtable: *const #vtable_ident,
            drop_data: extern "C" fn(*mut ::core::ffi::c_void),
            lease_data: *mut ::core::ffi::c_void,
            drop_lease: ::core::option::Option<extern "C" fn(*mut ::core::ffi::c_void)>,
            consumer_ctx: ::core::option::Option<::cordis_plugin_sdk::Context>,
        }

        // SAFETY: The underlying provider `Arc<dyn Erased>` is `Send + Sync + 'static`,
        // the vtable points to `'static` `extern "C"` trampolines, and `lease_data`
        // holds an `Arc` to `Send + Sync` host keepalive state.
        #[cfg(not(target_arch = "wasm32"))]
        unsafe impl ::core::marker::Send for #ffi_client_ident {}
        #[cfg(not(target_arch = "wasm32"))]
        unsafe impl ::core::marker::Sync for #ffi_client_ident {}

        #[cfg(not(target_arch = "wasm32"))]
        impl ::core::ops::Drop for #ffi_client_ident {
            fn drop(&mut self) {
                if !self.data.is_null() {
                    (self.drop_data)(self.data);
                    self.data = ::core::ptr::null_mut();
                }
                if let ::core::option::Option::Some(drop_lease) = self.drop_lease.take()
                    && !self.lease_data.is_null()
                {
                    drop_lease(self.lease_data);
                    self.lease_data = ::core::ptr::null_mut();
                }
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        impl #erased_trait_ident for #ffi_client_ident {
            #(#ffi_client_methods)*
        }

        #[doc(hidden)]
        struct #portable_client_ident {
            transport: ::std::sync::Arc<dyn ::cordis_plugin_sdk::PortableTransport>,
        }

        impl #erased_trait_ident for #portable_client_ident {
            #(#portable_client_methods)*
        }

        #[doc = #service_doc]
        #[derive(Clone)]
        #vis struct #service_ident {
            inner: ::std::sync::Arc<dyn #erased_trait_ident>,
        }

        impl #service_ident {
            /// Canonical Cordis service slot name.
            pub const SERVICE_NAME: &'static str = #service_name;

            /// Wraps a concrete implementation of the service trait for
            /// publication via `ctx.provide(...)`.
            pub fn new<__T: #trait_ident + ::core::marker::Send + ::core::marker::Sync + 'static>(
                implementation: __T,
            ) -> Self {
                Self {
                    inner: ::std::sync::Arc::new(implementation),
                }
            }

            /// Wraps a negotiated multi-codec [`cordis_plugin_sdk::PortableTransport`]
            /// (`rkyv` for Rust-to-Rust Wasm, `cbor`/`json` for polyglot peers)
            /// behind the exact same typed Service handle.
            pub fn from_portable_transport(
                transport: ::std::sync::Arc<dyn ::cordis_plugin_sdk::PortableTransport>,
            ) -> Self {
                Self {
                    inner: ::std::sync::Arc::new(#portable_client_ident { transport }),
                }
            }

            /// Dispatches a portable wire call in `codec` (`rkyv`, `cbor`, or `json`)
            /// to the underlying Service implementation.
            pub fn dispatch_portable<'__cordis>(
                &'__cordis self,
                __cordis_method: &'__cordis str,
                __cordis_codec: ::cordis_plugin_sdk::WireCodec,
                __cordis_args_bytes: &'__cordis [u8],
            ) -> ::cordis_plugin_sdk::BoxFuture<
                '__cordis,
                ::core::result::Result<
                    ::cordis_plugin_sdk::AlignedBytes16,
                    ::cordis_plugin_sdk::PluginError,
                >,
            > {
                ::std::boxed::Box::pin(async move {
                    match __cordis_method {
                        #(#portable_dispatch_arms,)*
                        other => ::core::result::Result::Err(
                            ::cordis_plugin_sdk::PluginError::with_code(
                                "cordis/unknown-method",
                                ::std::format!("unknown method `{other}` on service `{}`", #service_name),
                            ),
                        ),
                    }
                })
            }

            #(#wrapper_methods)*
        }

        #core_service_impl

        impl ::cordis_plugin_sdk::CordisServiceContract for #service_ident {
            const SERVICE_NAME: &'static str = #service_name;
            const PORTABLE_ENABLED: bool = #is_portable;
            const PORTABLE_CODEC_MASK: u8 = #portable_codec_mask;

            fn from_portable_transport_contract(
                transport: ::std::sync::Arc<dyn ::cordis_plugin_sdk::PortableTransport>,
            ) -> ::core::option::Option<Self> {
                ::core::option::Option::Some(Self::from_portable_transport(transport))
            }

            fn dispatch_portable_contract<'__cordis>(
                &'__cordis self,
                method: &'__cordis str,
                codec: ::cordis_plugin_sdk::WireCodec,
                payload: &'__cordis [u8],
            ) -> ::core::option::Option<
                ::cordis_plugin_sdk::BoxFuture<
                    '__cordis,
                    ::core::result::Result<
                        ::cordis_plugin_sdk::AlignedBytes16,
                        ::cordis_plugin_sdk::PluginError,
                    >,
                >,
            > {
                if #is_portable {
                    ::core::option::Option::Some(self.dispatch_portable(method, codec, payload))
                } else {
                    ::core::option::Option::None
                }
            }

            #[cfg(not(target_arch = "wasm32"))]
            fn into_portable_endpoint(
                self,
            ) -> ::core::option::Option<(
                *mut ::core::ffi::c_void,
                ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::PortableDispatchFn,
                extern "C" fn(*mut ::core::ffi::c_void),
            )> {
                #into_portable_endpoint_body
            }
            #[cfg(not(target_arch = "wasm32"))]
            const ABI_REPORT: &'static ::cordis_plugin_sdk::AbiTypeReport = &const {
                ::cordis_plugin_sdk::abi_report::struct_report(
                    #service_name,
                    "cordis.service.vtable",
                    #service_report_chain,
                )
            };

            #[cfg(not(target_arch = "wasm32"))]
            fn into_native_endpoint(
                self,
            ) -> (
                *mut ::core::ffi::c_void,
                extern "C" fn(*mut ::core::ffi::c_void),
            ) {
                #(#trampoline_fns)*

                extern "C" fn __cordis_clone_data(
                    data: *mut ::core::ffi::c_void,
                ) -> *mut ::core::ffi::c_void {
                    match ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                        if data.is_null() {
                            return ::core::ptr::null_mut();
                        }
                        let arc = unsafe {
                            &*(data as *const ::std::sync::Arc<#provider_state_ident>)
                        };
                        ::std::boxed::Box::into_raw(::std::boxed::Box::new(::std::sync::Arc::clone(arc)))
                            as *mut ::core::ffi::c_void
                    })) {
                        ::core::result::Result::Ok(ptr) => ptr,
                        ::core::result::Result::Err(payload) => {
                            ::cordis_plugin_sdk::__private::drop_panic_payload(payload);
                            ::core::ptr::null_mut()
                        }
                    }
                }

                extern "C" fn __cordis_drop_data(data: *mut ::core::ffi::c_void) {
                    if let ::core::result::Result::Err(payload) =
                        ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                            if !data.is_null() {
                                unsafe {
                                    drop(::std::boxed::Box::from_raw(
                                        data as *mut ::std::sync::Arc<#provider_state_ident>,
                                    ));
                                }
                            }
                        }))
                    {
                        ::cordis_plugin_sdk::__private::drop_panic_payload(payload);
                    }
                }

                extern "C" fn __cordis_drop_endpoint(ep: *mut ::core::ffi::c_void) {
                    if let ::core::result::Result::Err(payload) =
                        ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                            if !ep.is_null() {
                                let boxed = unsafe {
                                    ::std::boxed::Box::from_raw(ep as *mut #raw_endpoint_ident)
                                };
                                (boxed.drop_data)(boxed.data);
                            }
                        }))
                    {
                        ::cordis_plugin_sdk::__private::drop_panic_payload(payload);
                    }
                }

                static #vtable_static_ident: #vtable_ident = #vtable_ident {
                    #(#vtable_inits,)*
                };

                let __cordis_state = ::std::sync::Arc::new(#provider_state_ident {
                    inner: self.inner,
                    host_perm: ::cordis_plugin_sdk::permissions::OwnedHostPermissionCheck::capture_current(),
                });
                let data = ::std::boxed::Box::into_raw(::std::boxed::Box::new(__cordis_state))
                    as *mut ::core::ffi::c_void;
                let ep = ::std::boxed::Box::into_raw(::std::boxed::Box::new(#raw_endpoint_ident {
                    data,
                    vtable: &#vtable_static_ident as *const #vtable_ident,
                    clone_data: __cordis_clone_data,
                    drop_data: __cordis_drop_data,
                })) as *mut ::core::ffi::c_void;
                (ep, __cordis_drop_endpoint)
            }

            #[cfg(not(target_arch = "wasm32"))]
            unsafe fn from_native_endpoint(
                lease: ::cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::AbiNativeServiceLease,
            ) -> Self {
                struct LeaseGuard {
                    data: *mut ::core::ffi::c_void,
                    drop_fn: ::core::option::Option<extern "C" fn(*mut ::core::ffi::c_void)>,
                }
                impl ::core::ops::Drop for LeaseGuard {
                    fn drop(&mut self) {
                        if let ::core::option::Option::Some(f) = self.drop_fn.take()
                            && !self.data.is_null()
                        {
                            f(self.data);
                        }
                    }
                }
                let (ptr, lease_data, drop_lease) = lease.into_parts();
                let mut guard = LeaseGuard {
                    data: lease_data,
                    drop_fn: drop_lease,
                };
                assert!(
                    !ptr.is_null() && (ptr as *const #raw_endpoint_ident).is_aligned(),
                    "cordis native service endpoint pointer is null or misaligned"
                );
                let ep = unsafe { &*(ptr as *const #raw_endpoint_ident) };
                assert!(
                    !ep.vtable.is_null() && ep.vtable.is_aligned(),
                    "cordis native service vtable pointer is null or misaligned"
                );
                let cloned = (ep.clone_data)(ep.data);
                assert!(!cloned.is_null(), "cordis native service clone_data returned null");
                let client = #ffi_client_ident {
                    data: cloned,
                    vtable: ep.vtable,
                    drop_data: ep.drop_data,
                    lease_data: guard.data,
                    drop_lease: guard.drop_fn.take(),
                    consumer_ctx: ::cordis_plugin_sdk::__private::current_stream_consumer_context(),
                };
                Self {
                    inner: ::std::sync::Arc::new(client),
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{has_attr_with_key, validate_locales_lit};
    use proc_macro2::Span;
    use syn::LitStr;

    #[test]
    fn validate_locales_lit_rejects_windows_drive_letter_paths() {
        for bad in ["C:/Windows/System32", "C:locales"] {
            let lit = LitStr::new(bad, Span::call_site());
            let err = validate_locales_lit(&lit)
                .expect_err(&format!("expected `{bad}` to be rejected"));
            let msg = err.to_string();
            assert!(
                msg.contains(':') && msg.contains("Windows drive-letter"),
                "unexpected error message for `{bad}`: {msg}"
            );
        }

        for good in ["locales", "assets/locales"] {
            let lit = LitStr::new(good, Span::call_site());
            validate_locales_lit(&lit)
                .unwrap_or_else(|e| panic!("expected `{good}` to be accepted, got: {e}"));
        }
    }

    #[test]
    fn has_attr_with_key_handles_generic_types_and_expr_values() {
        let item: syn::ItemStruct = syn::parse_quote! {
            #[rkyv(as = ArchivedWrapper<u32, Vec<String>>, crate = ::my_rkyv)]
            #[serde(rename_all = "camelCase", crate = "::my_serde")]
            struct Wrapper(u32);
        };
        assert!(has_attr_with_key(&item.attrs, "rkyv", "crate"));
        assert!(has_attr_with_key(&item.attrs, "serde", "crate"));
        assert!(!has_attr_with_key(&item.attrs, "rkyv", "remote"));
    }
}
