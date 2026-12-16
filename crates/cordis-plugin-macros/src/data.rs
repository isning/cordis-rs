use proc_macro::TokenStream;
use quote::quote;
use syn::{Item, ItemEnum, ItemStruct};

fn has_crate_attr(attrs: &[syn::Attribute], attr_name: &str) -> bool {
    attrs.iter().any(|a| {
        if !a.path().is_ident(attr_name) {
            return false;
        }
        let Ok(list) = a.meta.require_list() else {
            return false;
        };
        let mut iter = list.tokens.clone().into_iter().peekable();
        let mut at_segment_start = true;
        let mut angle_depth: usize = 0;
        let mut prev_dash = false;
        while let Some(tt) = iter.next() {
            if at_segment_start {
                if let proc_macro2::TokenTree::Ident(id) = &tt
                    && id == "crate"
                    && matches!(
                        iter.peek(),
                        Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '='
                    )
                {
                    return true;
                }
                at_segment_start = false;
            }
            if let proc_macro2::TokenTree::Punct(p) = &tt {
                match p.as_char() {
                    ',' if angle_depth == 0 => {
                        at_segment_start = true;
                        prev_dash = false;
                    }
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
        false
    })
}

fn has_repr_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("repr"))
}


fn field_has_serde_with(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        if !a.path().is_ident("serde") {
            return false;
        }
        let mut found = false;
        let _ = a.parse_nested_meta(|meta| {
            if meta.path.is_ident("with")
                || meta.path.is_ident("serialize_with")
                || meta.path.is_ident("deserialize_with")
            {
                found = true;
            }
            if meta.input.peek(syn::Token![=]) {
                let _ = meta.input.parse::<syn::Token![=]>();
                while !meta.input.is_empty() && !meta.input.peek(syn::Token![,]) {
                    let _ = meta.input.parse::<proc_macro2::TokenTree>();
                }
            } else if meta.input.peek(syn::token::Paren)
                || meta.input.peek(syn::token::Bracket)
                || meta.input.peek(syn::token::Brace)
            {
                let _ = meta.input.parse::<proc_macro2::TokenTree>();
            }
            Ok(())
        });
        found
    })
}

fn inject_array_serde_with(fields: &mut syn::Fields, serde_array_path: &str) {
    for field in fields.iter_mut() {
        if matches!(field.ty, syn::Type::Array(_)) && !field_has_serde_with(&field.attrs) {
            let attr: syn::Attribute = syn::parse_quote!(#[serde(with = #serde_array_path)]);
            field.attrs.push(attr);
        }
    }
}

pub fn expand(attr: TokenStream, item: TokenStream) -> TokenStream {
    let (sdk, sdk_str) = crate::sdk_crate_path();
    let serde_crate_attr = format!("{sdk_str}::__private::serde");
    let serde_array_path = format!("{sdk_str}::__private::serde_array");
    if !attr.is_empty() {
        return syn::Error::new(
            proc_macro2::Span::call_site(),
            "#[cordis_data] does not accept arguments",
        )
        .to_compile_error()
        .into();
    }

    let mut parsed = match syn::parse::<Item>(item) {
        Ok(it) => it,
        Err(e) => return e.to_compile_error().into(),
    };

    match &mut parsed {
        Item::Struct(item_struct) => {
            inject_array_serde_with(&mut item_struct.fields, &serde_array_path);
        }
        Item::Enum(item_enum) => {
            for variant in &mut item_enum.variants {
                inject_array_serde_with(&mut variant.fields, &serde_array_path);
            }
        }
        _ => {}
    }

    match parsed {
        Item::Struct(ItemStruct {
            ref ident,
            ref generics,
            ref attrs,
            ..
        }) => {
            if !generics.params.is_empty() {
                return syn::Error::new_spanned(
                    generics,
                    "#[cordis_data] does not support generic parameters",
                )
                .to_compile_error()
                .into();
            }
            let repr_attr = if has_repr_attr(attrs) {
                quote! {}
            } else {
                quote! { #[repr(C)] }
            };
            let serde_crate_attr = if has_crate_attr(attrs, "serde") {
                quote! {}
            } else {
                quote! { #[serde(crate = #serde_crate_attr)] }
            };
            let rkyv_crate_attr = if has_crate_attr(attrs, "rkyv") {
                quote! {}
            } else {
                quote! { #[rkyv(crate = #sdk::__private::rkyv)] }
            };
            let layout_tag = ident.to_string();
            quote! {
                #repr_attr
                #[derive(
                    ::core::clone::Clone,
                    ::core::fmt::Debug,
                    #sdk::__private::serde::Serialize,
                    #sdk::__private::serde::Deserialize,
                    #sdk::__private::rkyv::Archive,
                    #sdk::__private::rkyv::Serialize,
                    #sdk::__private::rkyv::Deserialize,
                )]
                #rkyv_crate_attr
                #serde_crate_attr
                #parsed

                impl #sdk::CordisFfiTransfer for #ident {
                    type Abi = #sdk::__private::cordis_plugin_abi::bytes::AbiBytes;
                    const ABI_LAYOUT_TAG: &'static str = #layout_tag;

                    fn into_abi(self) -> #sdk::PluginResult<Self::Abi> {
                        #sdk::portable_codec::encode_portable(
                            #sdk::__private::cordis_plugin_abi::v1::WireCodec::Rkyv,
                            &self,
                        )
                    }

                    fn from_abi(
                        abi: Self::Abi,
                        _ctx: &#sdk::Context,
                    ) -> #sdk::PluginResult<Self> {
                        #sdk::portable_codec::decode_portable(
                            #sdk::__private::cordis_plugin_abi::v1::WireCodec::Rkyv,
                            &abi,
                        )
                    }
                }
            }
            .into()
        }
        Item::Enum(ItemEnum {
            ref ident,
            ref generics,
            ref attrs,
            ref variants,
            ..
        }) => {
            if !generics.params.is_empty() {
                return syn::Error::new_spanned(
                    generics,
                    "#[cordis_data] does not support generic parameters",
                )
                .to_compile_error()
                .into();
            }
            if variants.is_empty() {
                return syn::Error::new_spanned(
                    ident,
                    "#[cordis_data] enum must have at least one variant",
                )
                .to_compile_error()
                .into();
            }
            let repr_attr = if has_repr_attr(attrs) {
                quote! {}
            } else {
                quote! { #[repr(C, u8)] }
            };
            let serde_crate_attr = if has_crate_attr(attrs, "serde") {
                quote! {}
            } else {
                quote! { #[serde(crate = #serde_crate_attr)] }
            };
            let rkyv_crate_attr = if has_crate_attr(attrs, "rkyv") {
                quote! {}
            } else {
                quote! { #[rkyv(crate = #sdk::__private::rkyv)] }
            };
            let layout_tag = ident.to_string();
            quote! {
                #repr_attr
                #[derive(
                    ::core::clone::Clone,
                    ::core::fmt::Debug,
                    #sdk::__private::serde::Serialize,
                    #sdk::__private::serde::Deserialize,
                    #sdk::__private::rkyv::Archive,
                    #sdk::__private::rkyv::Serialize,
                    #sdk::__private::rkyv::Deserialize,
                )]
                #rkyv_crate_attr
                #serde_crate_attr
                #parsed

                impl #sdk::CordisFfiTransfer for #ident {
                    type Abi = #sdk::__private::cordis_plugin_abi::bytes::AbiBytes;
                    const ABI_LAYOUT_TAG: &'static str = #layout_tag;

                    fn into_abi(self) -> #sdk::PluginResult<Self::Abi> {
                        #sdk::portable_codec::encode_portable(
                            #sdk::__private::cordis_plugin_abi::v1::WireCodec::Rkyv,
                            &self,
                        )
                    }

                    fn from_abi(
                        abi: Self::Abi,
                        _ctx: &#sdk::Context,
                    ) -> #sdk::PluginResult<Self> {
                        #sdk::portable_codec::decode_portable(
                            #sdk::__private::cordis_plugin_abi::v1::WireCodec::Rkyv,
                            &abi,
                        )
                    }
                }
            }
            .into()
        }
        other => syn::Error::new_spanned(
            other,
            "#[cordis_data] can only be applied to a struct or enum",
        )
        .to_compile_error()
        .into(),
    }
}
