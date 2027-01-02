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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenameAll {
    Lowercase,
    Uppercase,
    PascalCase,
    CamelCase,
    SnakeCase,
    ScreamingSnakeCase,
    KebabCase,
    ScreamingKebabCase,
}

impl RenameAll {
    fn parse(rule: &str) -> Result<Self, String> {
        match rule {
            "lowercase" => Ok(Self::Lowercase),
            "UPPERCASE" => Ok(Self::Uppercase),
            "PascalCase" => Ok(Self::PascalCase),
            "camelCase" => Ok(Self::CamelCase),
            "snake_case" => Ok(Self::SnakeCase),
            "SCREAMING_SNAKE_CASE" => Ok(Self::ScreamingSnakeCase),
            "kebab-case" => Ok(Self::KebabCase),
            "SCREAMING-KEBAB-CASE" => Ok(Self::ScreamingKebabCase),
            other => Err(format!(
                "unknown serde rename_all rule `{other}`; expected one of: \
                 lowercase, UPPERCASE, PascalCase, camelCase, snake_case, \
                 SCREAMING_SNAKE_CASE, kebab-case, SCREAMING-KEBAB-CASE"
            )),
        }
    }

    fn apply_to_field(self, field: &str) -> String {
        match self {
            Self::Lowercase | Self::SnakeCase => field.to_owned(),
            Self::Uppercase | Self::ScreamingSnakeCase => field.to_ascii_uppercase(),
            Self::PascalCase => {
                let mut pascal = String::new();
                let mut capitalize = true;
                for ch in field.chars() {
                    if ch == '_' {
                        capitalize = true;
                    } else if capitalize {
                        pascal.push(ch.to_ascii_uppercase());
                        capitalize = false;
                    } else {
                        pascal.push(ch);
                    }
                }
                pascal
            }
            Self::CamelCase => {
                let pascal = Self::PascalCase.apply_to_field(field);
                let mut chars = pascal.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_ascii_lowercase(), chars.as_str()),
                    None => String::new(),
                }
            }
            Self::KebabCase => field.replace('_', "-"),
            Self::ScreamingKebabCase => field.replace('_', "-").to_ascii_uppercase(),
        }
    }
}

#[derive(Default)]
struct SerdeContainerInfo {
    rename_all: Option<RenameAll>,
    has_default: bool,
}

fn parse_container_serde_attrs(attrs: &[Attribute]) -> syn::Result<SerdeContainerInfo> {
    let mut out = SerdeContainerInfo::default();
    for attr in attrs {
        if attr.path().is_ident("plugin_config") {
            return Err(syn::Error::new_spanned(
                attr,
                "#[plugin_config(...)] is only supported on fields, not on containers",
            ));
        }
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename_all") {
                if meta.input.peek(syn::Token![=]) {
                    let val = meta.value()?;
                    let lit: LitStr = val.parse()?;
                    let rule = RenameAll::parse(&lit.value())
                        .map_err(|msg| syn::Error::new_spanned(&lit, msg))?;
                    out.rename_all = Some(rule);
                } else {
                    meta.parse_nested_meta(|nested| {
                        if nested.path.is_ident("deserialize") {
                            let val = nested.value()?;
                            let lit: LitStr = val.parse()?;
                            let rule = RenameAll::parse(&lit.value())
                                .map_err(|msg| syn::Error::new_spanned(&lit, msg))?;
                            out.rename_all = Some(rule);
                        } else {
                            crate::skip_meta_rhs(nested.input)?;
                        }
                        Ok(())
                    })?;
                }
            } else if meta.path.is_ident("default") {
                out.has_default = true;
                crate::skip_meta_rhs(meta.input)?;
            } else {
                crate::skip_meta_rhs(meta.input)?;
            }
            Ok(())
        })?;
    }
    Ok(out)
}

fn parse_serde_field_attrs(attrs: &[Attribute]) -> syn::Result<SerdeFieldInfo> {
    let mut info = SerdeFieldInfo::default();
    for attr in attrs {
        if attr.path().is_ident("plugin_config") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("skip") {
                    if !meta.input.is_empty() && !meta.input.peek(syn::Token![,]) {
                        return Err(meta.error("`skip` does not accept arguments"));
                    }
                    info.skip = true;
                    Ok(())
                } else {
                    Err(meta.error("unknown #[plugin_config] attribute; expected `skip`"))
                }
            })?;
            continue;
        }
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                if meta.input.peek(syn::Token![=]) {
                    let val = meta.value()?;
                    let lit: LitStr = val.parse()?;
                    info.rename = Some(lit.value());
                } else {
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
                crate::skip_meta_rhs(meta.input)?;
            }
            Ok(())
        })?;
    }
    Ok(info)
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
    let container_serde = match parse_container_serde_attrs(&derive.attrs) {
        Ok(info) => info,
        Err(e) => return e.to_compile_error().into(),
    };
    let rename_all = container_serde.rename_all;
    let container_has_default = container_serde.has_default;
    let mut has_flatten = false;

    let schema_body = match &derive.data {
        Data::Struct(ds) => match &ds.fields {
            Fields::Named(named) => {
                let mut stmts = Vec::new();
                for field in &named.named {
                    let serde_info = match parse_serde_field_attrs(&field.attrs) {
                        Ok(info) => info,
                        Err(e) => return e.to_compile_error().into(),
                    };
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
                    } else if let Some(rule) = rename_all {
                        rule.apply_to_field(&raw_name)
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
                let mut active_fields = Vec::new();
                for f in &unnamed.unnamed {
                    match parse_serde_field_attrs(&f.attrs) {
                        Ok(info) => {
                            if !info.skip {
                                active_fields.push(f);
                            }
                        }
                        Err(e) => return e.to_compile_error().into(),
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::RenameAll;

    struct RenameAllCase {
        rule: &'static str,
        input: &'static str,
        expected: Option<&'static str>,
    }

    #[test]
    fn rename_all_eight_variant_table_and_unknown_rejection() {
        let cases = [
            RenameAllCase {
                rule: "lowercase",
                input: "my_field",
                expected: Some("my_field"),
            },
            RenameAllCase {
                rule: "UPPERCASE",
                input: "my_field",
                expected: Some("MY_FIELD"),
            },
            RenameAllCase {
                rule: "PascalCase",
                input: "my_field_name",
                expected: Some("MyFieldName"),
            },
            RenameAllCase {
                rule: "camelCase",
                input: "my_field_name",
                expected: Some("myFieldName"),
            },
            RenameAllCase {
                rule: "snake_case",
                input: "my_field_name",
                expected: Some("my_field_name"),
            },
            RenameAllCase {
                rule: "SCREAMING_SNAKE_CASE",
                input: "my_field_name",
                expected: Some("MY_FIELD_NAME"),
            },
            RenameAllCase {
                rule: "kebab-case",
                input: "my_field_name",
                expected: Some("my-field-name"),
            },
            RenameAllCase {
                rule: "SCREAMING-KEBAB-CASE",
                input: "my_field_name",
                expected: Some("MY-FIELD-NAME"),
            },
            RenameAllCase {
                rule: "unknown_rule",
                input: "my_field",
                expected: None,
            },
        ];

        for case in cases {
            match case.expected {
                Some(exp) => {
                    let parsed = RenameAll::parse(case.rule).expect("valid rename_all rule");
                    assert_eq!(
                        parsed.apply_to_field(case.input),
                        exp,
                        "rule `{}`",
                        case.rule
                    );
                }
                None => {
                    assert!(
                        RenameAll::parse(case.rule).is_err(),
                        "unknown rule `{}` must fail",
                        case.rule
                    );
                }
            }
        }
    }

    struct SkipMetaRhsCase {
        name: &'static str,
        tokens: &'static str,
        expect_ok: bool,
    }

    #[test]
    fn skip_meta_rhs_table() {
        let cases = [
            SkipMetaRhsCase {
                name: "nested-generics",
                tokens: r#"= foo::<Vec<u8>>, next"#,
                expect_ok: true,
            },
            SkipMetaRhsCase {
                name: "quoted-literal",
                tokens: r#"= "a, b<c", next"#,
                expect_ok: true,
            },
            SkipMetaRhsCase {
                name: "closure-arrow",
                tokens: r#"= |x: i32| -> i32 { x + 1 }, next"#,
                expect_ok: true,
            },
            SkipMetaRhsCase {
                name: "unclosed-angle-bracket",
                tokens: r#"= foo::<Vec<u8>"#,
                expect_ok: false,
            },
        ];

        for case in cases {
            let res: syn::Result<()> = syn::parse::Parser::parse_str(
                |input: syn::parse::ParseStream<'_>| {
                    crate::skip_meta_rhs(input)?;
                    if input.peek(syn::Token![,]) {
                        let _ = input.parse::<syn::Token![,]>()?;
                        let _: syn::Ident = input.parse()?;
                    }
                    Ok(())
                },
                case.tokens,
            );
            assert_eq!(
                res.is_ok(),
                case.expect_ok,
                "skip_meta_rhs case `{}` got {:?}",
                case.name,
                res
            );
        }
    }
}
