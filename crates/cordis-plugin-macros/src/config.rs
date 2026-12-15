use proc_macro::TokenStream;
use quote::quote;
use syn::{Attribute, Data, DeriveInput, Fields, Lit, LitStr, Meta};

#[derive(Default)]
struct SerdeFieldInfo {
    rename: Option<String>,
    has_default: bool,
    skip: bool,
    flatten: bool,
}

fn parse_container_rename_all(attrs: &[Attribute]) -> Option<String> {
    let mut out = None;
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename_all") {
                if meta.input.peek(syn::Token![=]) {
                    let val = meta.value()?;
                    let lit: LitStr = val.parse()?;
                    out = Some(lit.value());
                } else {
                    // e.g. `rename_all(serialize = "...", deserialize = "...")`
                    meta.parse_nested_meta(|nested| {
                        if nested.path.is_ident("deserialize") {
                            let val = nested.value()?;
                            let lit: LitStr = val.parse()?;
                            out = Some(lit.value());
                        } else if nested.input.peek(syn::Token![=]) {
                            let val = nested.value()?;
                            let _: Lit = val.parse()?;
                        }
                        Ok(())
                    })?;
                }
            }
            Ok(())
        });
    }
    out
}

fn apply_rename_all(name: &str, rule: &str) -> String {
    match rule {
        "camelCase" => {
            let mut out = String::with_capacity(name.len());
            let mut upper_next = false;
            for ch in name.chars() {
                if ch == '_' {
                    upper_next = !out.is_empty();
                } else if upper_next {
                    out.extend(ch.to_uppercase());
                    upper_next = false;
                } else {
                    out.push(ch);
                }
            }
            out
        }
        "PascalCase" => {
            let mut out = String::with_capacity(name.len());
            let mut upper_next = true;
            for ch in name.chars() {
                if ch == '_' {
                    upper_next = true;
                } else if upper_next {
                    out.extend(ch.to_uppercase());
                    upper_next = false;
                } else {
                    out.push(ch);
                }
            }
            out
        }
        "kebab-case" => name.replace('_', "-"),
        "SCREAMING_SNAKE_CASE" => name.to_uppercase(),
        "SCREAMING-KEBAB-CASE" => name.replace('_', "-").to_uppercase(),
        "lowercase" => name.to_lowercase(),
        "UPPERCASE" => name.to_uppercase(),
        _ => name.to_owned(),
    }
}

fn parse_serde_field_attrs(attrs: &[Attribute]) -> SerdeFieldInfo {
    let mut info = SerdeFieldInfo::default();
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                if meta.input.peek(syn::Token![=]) {
                    let val = meta.value()?;
                    let lit: LitStr = val.parse()?;
                    info.rename = Some(lit.value());
                } else {
                    // e.g. `rename(serialize = "...", deserialize = "...")`
                    meta.parse_nested_meta(|nested| {
                        if nested.path.is_ident("deserialize") {
                            let val = nested.value()?;
                            let lit: LitStr = val.parse()?;
                            info.rename = Some(lit.value());
                        } else if nested.input.peek(syn::Token![=]) {
                            let val = nested.value()?;
                            let _: Lit = val.parse()?;
                        }
                        Ok(())
                    })?;
                }
            } else if meta.path.is_ident("default") {
                info.has_default = true;
                if meta.input.peek(syn::Token![=]) {
                    let val = meta.value()?;
                    let _: Lit = val.parse()?;
                }
            } else if meta.path.is_ident("skip") || meta.path.is_ident("skip_deserializing") {
                info.skip = true;
            } else if meta.path.is_ident("flatten") {
                info.flatten = true;
            }
            Ok(())
        });
    }
    info
}

fn extract_doc_string(attrs: &[Attribute]) -> Option<String> {
    let mut lines = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Meta::NameValue(nv) = &attr.meta
            && let syn::Expr::Lit(expr_lit) = &nv.value
            && let Lit::Str(lit) = &expr_lit.lit
        {
            lines.push(lit.value().trim().to_owned());
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

pub fn expand(input: TokenStream) -> TokenStream {
    let derive = match syn::parse::<DeriveInput>(input) {
        Ok(d) => d,
        Err(e) => return e.to_compile_error().into(),
    };

    let ident = &derive.ident;
    let title = ident.to_string();
    let (impl_generics, ty_generics, where_clause) = derive.generics.split_for_impl();
    let rename_all = parse_container_rename_all(&derive.attrs);
    let mut has_flatten = false;

    let field_entries = match &derive.data {
        Data::Struct(ds) => match &ds.fields {
            Fields::Named(named) => {
                let mut stmts = Vec::new();
                for field in &named.named {
                    let serde_info = parse_serde_field_attrs(&field.attrs);
                    if serde_info.skip {
                        continue;
                    }
                    if serde_info.flatten {
                        has_flatten = true;
                        continue;
                    }
                    let raw_name = field
                        .ident
                        .as_ref()
                        .map(|i| i.to_string())
                        .unwrap_or_default();
                    let field_name = if let Some(explicit) = serde_info.rename {
                        explicit
                    } else if let Some(ref rule) = rename_all {
                        apply_rename_all(&raw_name, rule)
                    } else {
                        raw_name
                    };
                    let ty = &field.ty;
                    let has_default = serde_info.has_default;
                    let doc_stmt = match extract_doc_string(&field.attrs) {
                        Some(doc) => quote! {
                            if let ::cordis_plugin_sdk::__private::serde_json::Value::Object(ref mut map) = prop {
                                map.insert(
                                    ::std::string::String::from("description"),
                                    ::cordis_plugin_sdk::__private::serde_json::Value::String(
                                        ::std::string::String::from(#doc),
                                    ),
                                );
                            }
                        },
                        None => quote! {},
                    };
                    stmts.push(quote! {
                        {
                            let mut prop = <#ty as ::cordis_plugin_sdk::JsonSchemaType>::schema();
                            #doc_stmt
                            properties.insert(::std::string::String::from(#field_name), prop);
                            if !#has_default && <#ty as ::cordis_plugin_sdk::JsonSchemaType>::IS_REQUIRED {
                                required.push(
                                    ::cordis_plugin_sdk::__private::serde_json::Value::String(
                                        ::std::string::String::from(#field_name),
                                    ),
                                );
                            }
                        }
                    });
                }
                quote! { #(#stmts)* }
            }
            Fields::Unit | Fields::Unnamed(_) => quote! {},
        },
        _ => {
            return syn::Error::new_spanned(
                ident,
                "#[derive(PluginConfig)] can only be derived for structs",
            )
            .to_compile_error()
            .into();
        }
    };

    let additional_props_stmt = if has_flatten {
        quote! {}
    } else {
        quote! {
            root.insert(
                ::std::string::String::from("additionalProperties"),
                ::cordis_plugin_sdk::__private::serde_json::Value::Bool(false),
            );
        }
    };

    quote! {
        impl #impl_generics ::cordis_plugin_sdk::PluginConfig for #ident #ty_generics #where_clause {
            fn json_schema() -> ::cordis_plugin_sdk::__private::serde_json::Value {
                let mut properties = ::cordis_plugin_sdk::__private::serde_json::Map::new();
                let mut required = ::std::vec::Vec::new();
                #field_entries
                let mut root = ::cordis_plugin_sdk::__private::serde_json::Map::new();
                root.insert(
                    ::std::string::String::from("$schema"),
                    ::cordis_plugin_sdk::__private::serde_json::Value::String(
                        ::std::string::String::from("https://json-schema.org/draft/2020-12/schema"),
                    ),
                );
                root.insert(
                    ::std::string::String::from("title"),
                    ::cordis_plugin_sdk::__private::serde_json::Value::String(
                        ::std::string::String::from(#title),
                    ),
                );
                root.insert(
                    ::std::string::String::from("type"),
                    ::cordis_plugin_sdk::__private::serde_json::Value::String(
                        ::std::string::String::from("object"),
                    ),
                );
                root.insert(
                    ::std::string::String::from("properties"),
                    ::cordis_plugin_sdk::__private::serde_json::Value::Object(properties),
                );
                if !required.is_empty() {
                    root.insert(
                        ::std::string::String::from("required"),
                        ::cordis_plugin_sdk::__private::serde_json::Value::Array(required),
                    );
                }
                #additional_props_stmt
                ::cordis_plugin_sdk::__private::serde_json::Value::Object(root)
            }
        }

        impl #impl_generics ::cordis_plugin_sdk::JsonSchemaType for #ident #ty_generics #where_clause {
            fn schema() -> ::cordis_plugin_sdk::__private::serde_json::Value {
                <Self as ::cordis_plugin_sdk::PluginConfig>::json_schema()
            }
        }
    }
    .into()
}
