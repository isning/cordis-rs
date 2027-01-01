use proc_macro::TokenStream;
use quote::quote;
use syn::{Item, ItemEnum, ItemStruct};

fn has_crate_attr(attrs: &[syn::Attribute], attr_name: &str) -> syn::Result<bool> {
    let mut found = false;
    for a in attrs {
        if !a.path().is_ident(attr_name) {
            continue;
        }
        a.parse_nested_meta(|meta| {
            if meta.path.is_ident("crate") && meta.input.peek(syn::Token![=]) {
                found = true;
            }
            crate::skip_meta_rhs(meta.input)
        })?;
    }
    Ok(found)
}

fn has_repr_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("repr"))
}

fn field_has_custom_or_skip_serde(attrs: &[syn::Attribute]) -> syn::Result<bool> {
    let mut skip_inject = false;
    for a in attrs {
        if !a.path().is_ident("serde") {
            continue;
        }
        a.parse_nested_meta(|meta| {
            if meta.path.is_ident("with")
                || meta.path.is_ident("serialize_with")
                || meta.path.is_ident("deserialize_with")
                || meta.path.is_ident("skip")
                || meta.path.is_ident("skip_serializing")
                || meta.path.is_ident("skip_deserializing")
            {
                skip_inject = true;
            }
            crate::skip_meta_rhs(meta.input)
        })?;
    }
    Ok(skip_inject)
}

fn is_option_of_array(ty: &syn::Type) -> bool {
    let syn::Type::Path(tp) = ty else {
        return false;
    };
    if tp.qself.is_some() {
        return false;
    }
    let Some(last) = tp.path.segments.last() else {
        return false;
    };
    if last.ident != "Option" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return false;
    };
    args.args.len() == 1
        && matches!(
            args.args.first(),
            Some(syn::GenericArgument::Type(syn::Type::Array(_)))
        )
}

fn inject_array_serde_with(
    fields: &mut syn::Fields,
    serde_array_path: &str,
    serde_option_array_path: &str,
) -> syn::Result<()> {
    for field in fields.iter_mut() {
        if field_has_custom_or_skip_serde(&field.attrs)? {
            continue;
        }
        if matches!(field.ty, syn::Type::Array(_)) {
            let attr: syn::Attribute = syn::parse_quote!(#[serde(with = #serde_array_path)]);
            field.attrs.push(attr);
        } else if is_option_of_array(&field.ty) {
            let attr: syn::Attribute = syn::parse_quote!(#[serde(with = #serde_option_array_path)]);
            field.attrs.push(attr);
        }
    }
    Ok(())
}

pub fn expand(attr: TokenStream, item: TokenStream) -> TokenStream {
    let (sdk, sdk_str) = crate::sdk_crate_path();
    let serde_crate_attr = format!("{sdk_str}::__private::serde");
    let serde_array_path = format!("{sdk_str}::__private::serde_array");
    let serde_option_array_path = format!("{sdk_str}::__private::serde_option_array");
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
            if let Err(e) = inject_array_serde_with(
                &mut item_struct.fields,
                &serde_array_path,
                &serde_option_array_path,
            ) {
                return e.to_compile_error().into();
            }
        }
        Item::Enum(item_enum) => {
            for variant in &mut item_enum.variants {
                if let Err(e) = inject_array_serde_with(
                    &mut variant.fields,
                    &serde_array_path,
                    &serde_option_array_path,
                ) {
                    return e.to_compile_error().into();
                }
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
            let has_serde_crate = match has_crate_attr(attrs, "serde") {
                Ok(v) => v,
                Err(e) => return e.to_compile_error().into(),
            };
            let serde_crate_attr = if has_serde_crate {
                quote! {}
            } else {
                quote! { #[serde(crate = #serde_crate_attr)] }
            };
            let has_rkyv_crate = match has_crate_attr(attrs, "rkyv") {
                Ok(v) => v,
                Err(e) => return e.to_compile_error().into(),
            };
            let rkyv_crate_attr = if has_rkyv_crate {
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
            let has_serde_crate = match has_crate_attr(attrs, "serde") {
                Ok(v) => v,
                Err(e) => return e.to_compile_error().into(),
            };
            let serde_crate_attr = if has_serde_crate {
                quote! {}
            } else {
                quote! { #[serde(crate = #serde_crate_attr)] }
            };
            let has_rkyv_crate = match has_crate_attr(attrs, "rkyv") {
                Ok(v) => v,
                Err(e) => return e.to_compile_error().into(),
            };
            let rkyv_crate_attr = if has_rkyv_crate {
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
