use proc_macro::TokenStream;
use quote::quote;
use syn::{Item, ItemEnum, ItemStruct};

fn has_serde_crate_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("serde")
            && a.meta
                .require_list()
                .ok()
                .is_some_and(|l| l.tokens.to_string().contains("crate"))
    })
}

fn has_repr_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("repr"))
}

pub fn expand(attr: TokenStream, item: TokenStream) -> TokenStream {
    let (sdk, sdk_str) = crate::sdk_crate_path();
    let serde_crate_attr = format!("{sdk_str}::__private::serde");
    if !attr.is_empty() {
        return syn::Error::new(
            proc_macro2::Span::call_site(),
            "#[cordis_data] does not accept arguments",
        )
        .to_compile_error()
        .into();
    }

    let parsed = match syn::parse::<Item>(item) {
        Ok(it) => it,
        Err(e) => return e.to_compile_error().into(),
    };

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
            let serde_crate_attr = if has_serde_crate_attr(attrs) {
                quote! {}
            } else {
                quote! { #[serde(crate = #serde_crate_attr)] }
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
                #[rkyv(crate = #sdk::__private::rkyv)]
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
            let serde_crate_attr = if has_serde_crate_attr(attrs) {
                quote! {}
            } else {
                quote! { #[serde(crate = #serde_crate_attr)] }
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
                #[rkyv(crate = #sdk::__private::rkyv)]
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
