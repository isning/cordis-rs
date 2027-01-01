use proc_macro::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Fields};

pub fn expand(input: TokenStream) -> TokenStream {
    let derive = match syn::parse::<DeriveInput>(input) {
        Ok(d) => d,
        Err(e) => return e.to_compile_error().into(),
    };
    let ident = &derive.ident;
    let (sdk, _) = crate::sdk_crate_path();

    match &derive.data {
        Data::Struct(ds) => match &ds.fields {
            Fields::Named(named) => {
                let mut inserts = Vec::new();
                let mut extracts = Vec::new();
                for field in &named.named {
                    let Some(field_ident) = &field.ident else {
                        continue;
                    };
                    let key = field_ident.to_string();
                    let ty = &field.ty;
                    inserts.push(quote! {
                        map.insert(
                            ::std::string::String::from(#key),
                            #sdk::portable_value::PortableValueCodec::to_portable_value(&self.#field_ident),
                        );
                    });
                    extracts.push(quote! {
                        #field_ident: {
                            let val = map.remove(#key).ok_or_else(|| {
                                #sdk::PluginError::new(::std::format!("missing field `{}`", #key))
                            })?;
                            <#ty as #sdk::portable_value::PortableValueCodec>::from_portable_value(val)?
                        }
                    });
                }
                quote! {
                    impl #sdk::portable_value::PortableValueCodec for #ident {
                        fn to_portable_value(&self) -> #sdk::portable_value::PortableValue {
                            let mut map = ::std::collections::BTreeMap::new();
                            #(#inserts)*
                            #sdk::portable_value::PortableValue::Map(map)
                        }

                        fn from_portable_value(
                            value: #sdk::portable_value::PortableValue,
                        ) -> #sdk::PluginResult<Self> {
                            let #sdk::portable_value::PortableValue::Map(mut map) = value else {
                                return ::core::result::Result::Err(#sdk::PluginError::new(
                                    "expected PortableValue::Map",
                                ));
                            };
                            ::core::result::Result::Ok(Self { #(#extracts),* })
                        }
                    }
                }
                .into()
            }
            _ => syn::Error::new_spanned(
                ident,
                "#[derive(PortableValue)] currently supports structs with named fields",
            )
            .to_compile_error()
            .into(),
        },
        _ => syn::Error::new_spanned(
            ident,
            "#[derive(PortableValue)] can only be derived for structs",
        )
        .to_compile_error()
        .into(),
    }
}
