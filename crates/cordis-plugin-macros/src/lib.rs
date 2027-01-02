//! Zero-feature procedural macros for idiomatic Cordis plugins, services,
//! data contracts, configuration schemas, and caller permission guards.
//!
//! All target- and feature-conditional code (such as `cordis_core::Plugin` and
//! `cordis_core::Service` impls) is routed through SDK declarative macros
//! (`::cordis_plugin_sdk::__private::if_host_static!` and
//! `::cordis_plugin_sdk::export_plugin!`), so this crate requires **zero**
//! Cargo features.

mod config;
mod data;
mod plugin;
mod portable_value;
mod require_perm;
mod service;

use proc_macro::TokenStream;

/// Marks an `async fn` as a Cordis plugin entry, generating a zero-sized
/// plugin struct implementing `cordis_plugin_sdk::CordisPluginEntry` (and
/// `cordis_core::Plugin` when `cordis-plugin-sdk/host-static` is active on
/// non-wasm32 targets).
///
/// Supported attributes:
/// - `name = "my.plugin"` (required, validated via `cordis-permissions-contract`)
/// - `version = "1.0.0"` (optional, defaults to `"0.1.0"`)
/// - `struct_name = MyPlugin` (optional, defaults to the function identifier)
/// - `inject = ["service.a", "service.b"]` (optional)
/// - `permissions = ["net:https", "db.sqlite:write"]` (optional)
/// - `locales = "locales"` (optional, validated relative path)
/// - `safe_unload = true | false` (optional, defaults to `false`)
/// - `export` or `export = true | false` (optional; `true` expands to
///   `::cordis_plugin_sdk::export_plugin!(#struct_ident);`)
#[proc_macro_attribute]
pub fn cordis_plugin(attr: TokenStream, item: TokenStream) -> TokenStream {
    plugin::expand(attr, item)
}

/// Marks a service trait as a Cordis service contract, generating
/// `<TraitName>Service` implementing `cordis_plugin_sdk::CordisService`
/// (and `cordis_core::Service` under `host-static`).
///
/// Supported attributes:
/// - `name = "my.service"` (required)
/// - `portable` or `portable = true | false` (optional; when enabled, enforces
///   that every method in the trait is `async fn`)
/// - `codecs = ["rkyv", "cbor", "json", "postcard"]` (optional)
#[proc_macro_attribute]
pub fn cordis_service(attr: TokenStream, item: TokenStream) -> TokenStream {
    service::expand(attr, item)
}

/// Annotates a DTO struct or enum for zero-copy `rkyv` + `serde` + FFI
/// transfer across Cordis plugin boundaries.
#[proc_macro_attribute]
pub fn cordis_data(attr: TokenStream, item: TokenStream) -> TokenStream {
    data::expand(attr, item)
}

/// Derives `cordis_plugin_sdk::PluginConfig` with Draft 2020-12 JSON Schema
/// generation using `cordis_plugin_sdk::JsonSchemaType` and standard `syn`
/// `#[serde(...)]` attribute parsing.
#[proc_macro_derive(PluginConfig, attributes(plugin_config))]
pub fn derive_plugin_config(input: TokenStream) -> TokenStream {
    config::expand(input)
}

/// Derives `cordis_plugin_sdk::portable_value::PortableValueCodec` for named-field structs.
#[proc_macro_derive(PortableValue)]
pub fn derive_portable_value(input: TokenStream) -> TokenStream {
    portable_value::expand(input)
}

/// Guards a sync or async function returning `PluginResult<T>` so it fails
/// closed with `cordis/permission-denied` unless the host-stamped direct caller
/// holds the specified custom permission ID.
#[proc_macro_attribute]
pub fn cordis_require_permission(attr: TokenStream, item: TokenStream) -> TokenStream {
    require_perm::expand(attr, item)
}

pub(crate) fn sdk_crate_path() -> (proc_macro2::TokenStream, String) {
    match proc_macro_crate::crate_name("cordis-plugin-sdk") {
        Ok(proc_macro_crate::FoundCrate::Itself) => {
            if std::env::var("CARGO_CRATE_NAME").as_deref() == Ok("cordis_plugin_sdk") {
                (quote::quote!(crate), "crate".to_owned())
            } else {
                (
                    quote::quote!(::cordis_plugin_sdk),
                    "::cordis_plugin_sdk".to_owned(),
                )
            }
        }
        Ok(proc_macro_crate::FoundCrate::Name(name)) => {
            let ident = proc_macro2::Ident::new(&name, proc_macro2::Span::call_site());
            (quote::quote!(::#ident), format!("::{name}"))
        }
        Err(_) => (
            quote::quote!(::cordis_plugin_sdk),
            "::cordis_plugin_sdk".to_owned(),
        ),
    }
}

pub(crate) fn skip_meta_rhs(input: syn::parse::ParseStream<'_>) -> syn::Result<()> {
    if input.peek(syn::Token![=]) {
        let _ = input.parse::<syn::Token![=]>()?;
        let mut angle_depth: usize = 0;
        let mut prev_dash = false;
        while !input.is_empty() && (angle_depth > 0 || !input.peek(syn::Token![,])) {
            let tt = input.parse::<proc_macro2::TokenTree>()?;
            if let proc_macro2::TokenTree::Punct(p) = &tt {
                match p.as_char() {
                    '<' => {
                        angle_depth = angle_depth.saturating_add(1);
                        prev_dash = false;
                    }
                    '>' if !prev_dash => {
                        angle_depth = angle_depth.saturating_sub(1);
                        prev_dash = false;
                    }
                    '-' => prev_dash = p.spacing() == proc_macro2::Spacing::Joint,
                    _ => prev_dash = false,
                }
            } else {
                prev_dash = false;
            }
        }
        if angle_depth > 0 {
            return Err(input.error("unclosed `<` generic delimiter in attribute value"));
        }
    } else if input.peek(syn::token::Paren) {
        let content;
        syn::parenthesized!(content in input);
        let _ = content.parse::<proc_macro2::TokenStream>()?;
    } else if input.peek(syn::token::Bracket) {
        let content;
        syn::bracketed!(content in input);
        let _ = content.parse::<proc_macro2::TokenStream>()?;
    } else if input.peek(syn::token::Brace) {
        let content;
        syn::braced!(content in input);
        let _ = content.parse::<proc_macro2::TokenStream>()?;
    }
    Ok(())
}
