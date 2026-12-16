use proc_macro::TokenStream;
use quote::quote;
use syn::{ItemFn, LitStr};

pub fn expand(attr: TokenStream, item: TokenStream) -> TokenStream {
    let (sdk, _) = crate::sdk_crate_path();
    let perm_lit = match syn::parse::<LitStr>(attr) {
        Ok(lit) => lit,
        Err(_) => {
            return syn::Error::new(
                proc_macro2::Span::call_site(),
                "#[cordis_require_permission(\"namespace:action\")] requires a string literal permission ID",
            )
            .to_compile_error()
            .into();
        }
    };

    let perm_val = perm_lit.value();
    if let Err(err) = cordis_permissions_contract::validate_custom_permission_id(&perm_val) {
        return syn::Error::new_spanned(
            perm_lit,
            format!("invalid custom permission ID `{perm_val}`: {err}"),
        )
        .to_compile_error()
        .into();
    }

    let mut func = match syn::parse::<ItemFn>(item) {
        Ok(f) => f,
        Err(e) => return e.to_compile_error().into(),
    };

    let orig_block = &func.block;
    let wrapped: syn::Block = syn::parse_quote!({
        #sdk::permissions::ensure_caller_has_permission(#perm_lit)?;
        #orig_block
    });
    *func.block = wrapped;

    quote!(#func).into()
}
