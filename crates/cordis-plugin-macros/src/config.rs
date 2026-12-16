use proc_macro::TokenStream;
use quote::quote;
use syn::ext::IdentExt;
use syn::{Attribute, Data, DeriveInput, Fields, Lit, LitStr, Meta};

#[derive(Default)]
struct SerdeFieldInfo {
    rename: Option<String>,
    has_default: bool,
    skip: bool,
    flatten: bool,
}

fn skip_meta_rhs(input: syn::parse::ParseStream<'_>) -> syn::Result<()> {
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
    } else if input.peek(syn::token::Paren) {
        let _content;
        syn::parenthesized!(_content in input);
    } else if input.peek(syn::token::Bracket) {
        let _content;
        syn::bracketed!(_content in input);
    } else if input.peek(syn::token::Brace) {
        let _content;
        syn::braced!(_content in input);
    }
    Ok(())
}

#[derive(Default)]
struct SerdeContainerInfo {
    rename_all: Option<String>,
    has_default: bool,
}

fn parse_container_serde_attrs(attrs: &[Attribute]) -> SerdeContainerInfo {
    let mut out = SerdeContainerInfo::default();
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename_all") {
                if meta.input.peek(syn::Token![=]) {
                    let val = meta.value()?;
                    let lit: LitStr = val.parse()?;
                    out.rename_all = Some(lit.value());
                } else {
                    // e.g. `rename_all(serialize = "...", deserialize = "...")`
                    meta.parse_nested_meta(|nested| {
                        if nested.path.is_ident("deserialize") {
                            let val = nested.value()?;
                            let lit: LitStr = val.parse()?;
                            out.rename_all = Some(lit.value());
                        } else {
                            skip_meta_rhs(nested.input)?;
                        }
                        Ok(())
                    })?;
                }
            } else if meta.path.is_ident("default") {
                out.has_default = true;
                skip_meta_rhs(meta.input)?;
            } else {
                skip_meta_rhs(meta.input)?;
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
            } else {
                skip_meta_rhs(meta.input)?;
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
    let (sdk, _) = crate::sdk_crate_path();
    let derive = match syn::parse::<DeriveInput>(input) {
        Ok(d) => d,
        Err(e) => return e.to_compile_error().into(),
    };

    let ident = &derive.ident;
    let title = ident.to_string();
    let mut cfg_generics = derive.generics.clone();
    let mut schema_generics = derive.generics.clone();
    for param in &derive.generics.params {
        if let syn::GenericParam::Type(tp) = param {
            let tp_ident = &tp.ident;
            cfg_generics
                .make_where_clause()
                .predicates
                .push(syn::parse_quote!(
                    #tp_ident: #sdk::JsonSchemaType + ::core::marker::Send + ::core::marker::Sync + 'static
                ));
            schema_generics
                .make_where_clause()
                .predicates
                .push(syn::parse_quote!(
                    #tp_ident: #sdk::JsonSchemaType + ::core::marker::Send + ::core::marker::Sync + 'static
                ));
        }
    }
    let (cfg_impl_generics, ty_generics, cfg_where_clause) = cfg_generics.split_for_impl();
    let (schema_impl_generics, _, schema_where_clause) = schema_generics.split_for_impl();
    let container_serde = parse_container_serde_attrs(&derive.attrs);
    let rename_all = container_serde.rename_all;
    let container_has_default = container_serde.has_default;
    let mut has_flatten = false;

    let schema_body = match &derive.data {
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
                        .map(|i| i.unraw().to_string())
                        .unwrap_or_default();
                    let field_name = if let Some(explicit) = serde_info.rename {
                        explicit
                    } else if let Some(ref rule) = rename_all {
                        apply_rename_all(&raw_name, rule)
                    } else {
                        raw_name
                    };
                    let ty = &field.ty;
                    let has_default = container_has_default || serde_info.has_default;
                    let doc_stmt = match extract_doc_string(&field.attrs) {
                        Some(doc) => quote! {
                            if let #sdk::__private::serde_json::Value::Object(ref mut map) = prop {
                                map.insert(
                                    ::std::string::String::from("description"),
                                    #sdk::__private::serde_json::Value::String(
                                        ::std::string::String::from(#doc),
                                    ),
                                );
                            }
                        },
                        None => quote! {},
                    };
                    stmts.push(quote! {
                        {
                            let mut prop = <#ty as #sdk::JsonSchemaType>::schema();
                            #doc_stmt
                            properties.insert(::std::string::String::from(#field_name), prop);
                            if !#has_default && <#ty as #sdk::JsonSchemaType>::IS_REQUIRED {
                                required.push(
                                    #sdk::__private::serde_json::Value::String(
                                        ::std::string::String::from(#field_name),
                                    ),
                                );
                            }
                        }
                    });
                }
                let additional_props_stmt = if has_flatten {
                    quote! {}
                } else {
                    quote! {
                        root.insert(
                            ::std::string::String::from("additionalProperties"),
                            #sdk::__private::serde_json::Value::Bool(false),
                        );
                    }
                };
                quote! {
                    let mut properties = #sdk::__private::serde_json::Map::new();
                    let mut required = ::std::vec::Vec::new();
                    #(#stmts)*
                    let mut root = #sdk::__private::serde_json::Map::new();
                    root.insert(
                        ::std::string::String::from("$schema"),
                        #sdk::__private::serde_json::Value::String(
                            ::std::string::String::from("https://json-schema.org/draft/2020-12/schema"),
                        ),
                    );
                    root.insert(
                        ::std::string::String::from("title"),
                        #sdk::__private::serde_json::Value::String(
                            ::std::string::String::from(#title),
                        ),
                    );
                    root.insert(
                        ::std::string::String::from("type"),
                        #sdk::__private::serde_json::Value::String(
                            ::std::string::String::from("object"),
                        ),
                    );
                    root.insert(
                        ::std::string::String::from("properties"),
                        #sdk::__private::serde_json::Value::Object(properties),
                    );
                    if !required.is_empty() {
                        root.insert(
                            ::std::string::String::from("required"),
                            #sdk::__private::serde_json::Value::Array(required),
                        );
                    }
                    #additional_props_stmt
                    #sdk::__private::serde_json::Value::Object(root)
                }
            }
            Fields::Unit => quote! {
                let mut root = #sdk::__private::serde_json::Map::new();
                root.insert(
                    ::std::string::String::from("$schema"),
                    #sdk::__private::serde_json::Value::String(
                        ::std::string::String::from("https://json-schema.org/draft/2020-12/schema"),
                    ),
                );
                root.insert(
                    ::std::string::String::from("title"),
                    #sdk::__private::serde_json::Value::String(
                        ::std::string::String::from(#title),
                    ),
                );
                root.insert(
                    ::std::string::String::from("type"),
                    #sdk::__private::serde_json::Value::String(
                        ::std::string::String::from("null"),
                    ),
                );
                #sdk::__private::serde_json::Value::Object(root)
            },
            Fields::Unnamed(unnamed) => {
                let active_fields: Vec<&syn::Field> = unnamed
                    .unnamed
                    .iter()
                    .filter(|f| !parse_serde_field_attrs(&f.attrs).skip)
                    .collect();
                if active_fields.len() == 1 {
                    let inner_ty = &active_fields[0].ty;
                    quote! {
                        let mut schema = <#inner_ty as #sdk::JsonSchemaType>::schema();
                        if let #sdk::__private::serde_json::Value::Object(ref mut map) = schema {
                            map.insert(
                                ::std::string::String::from("$schema"),
                                #sdk::__private::serde_json::Value::String(
                                    ::std::string::String::from("https://json-schema.org/draft/2020-12/schema"),
                                ),
                            );
                            map.insert(
                                ::std::string::String::from("title"),
                                #sdk::__private::serde_json::Value::String(
                                    ::std::string::String::from(#title),
                                ),
                            );
                        }
                        schema
                    }
                } else {
                    let item_schemas: Vec<_> = active_fields
                        .iter()
                        .map(|f| {
                            let ty = &f.ty;
                            quote! { <#ty as #sdk::JsonSchemaType>::schema() }
                        })
                        .collect();
                    let count = active_fields.len();
                    quote! {
                        let mut root = #sdk::__private::serde_json::Map::new();
                        root.insert(
                            ::std::string::String::from("$schema"),
                            #sdk::__private::serde_json::Value::String(
                                ::std::string::String::from("https://json-schema.org/draft/2020-12/schema"),
                            ),
                        );
                        root.insert(
                            ::std::string::String::from("title"),
                            #sdk::__private::serde_json::Value::String(
                                ::std::string::String::from(#title),
                            ),
                        );
                        root.insert(
                            ::std::string::String::from("type"),
                            #sdk::__private::serde_json::Value::String(
                                ::std::string::String::from("array"),
                            ),
                        );
                        root.insert(
                            ::std::string::String::from("prefixItems"),
                            #sdk::__private::serde_json::Value::Array(::std::vec![#(#item_schemas),*]),
                        );
                        root.insert(
                            ::std::string::String::from("minItems"),
                            <#sdk::__private::serde_json::Value as ::core::convert::From<_>>::from(#count),
                        );
                        root.insert(
                            ::std::string::String::from("maxItems"),
                            <#sdk::__private::serde_json::Value as ::core::convert::From<_>>::from(#count),
                        );
                        root.insert(
                            ::std::string::String::from("items"),
                            #sdk::__private::serde_json::Value::Bool(false),
                        );
                        #sdk::__private::serde_json::Value::Object(root)
                    }
                }
            }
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

    quote! {
        impl #cfg_impl_generics #sdk::PluginConfig for #ident #ty_generics #cfg_where_clause {
            fn json_schema() -> #sdk::__private::serde_json::Value {
                #schema_body
            }
        }

        impl #schema_impl_generics #sdk::JsonSchemaType for #ident #ty_generics #schema_where_clause {
            fn schema() -> #sdk::__private::serde_json::Value {
                <Self as #sdk::PluginConfig>::json_schema()
            }
        }
    }
    .into()
}
