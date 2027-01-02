use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::{Expr, ExprArray, FnArg, Ident, ItemFn, Lit, LitBool, LitStr, Token};

struct PluginArgs {
    name: Option<LitStr>,
    version: Option<LitStr>,
    struct_name: Option<Ident>,
    inject: Vec<LitStr>,
    permissions: Vec<LitStr>,
    locales: Option<LitStr>,
    safe_unload: bool,
    export: bool,
}

impl Parse for PluginArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self {
            name: None,
            version: None,
            struct_name: None,
            inject: Vec::new(),
            permissions: Vec::new(),
            locales: None,
            safe_unload: false,
            export: false,
        };

        while !input.is_empty() {
            let key: Ident = input.parse()?;
            let key_str = key.to_string();
            match key_str.as_str() {
                "name" => {
                    input.parse::<Token![=]>()?;
                    let lit: LitStr = input.parse()?;
                    let val = lit.value();
                    if let Err(err) = cordis_permissions_contract::validate_plugin_id(&val) {
                        return Err(syn::Error::new_spanned(
                            lit,
                            format!("invalid #[cordis_plugin] name `{val}`: {err}"),
                        ));
                    }
                    args.name = Some(lit);
                }
                "version" => {
                    input.parse::<Token![=]>()?;
                    let lit: LitStr = input.parse()?;
                    let val = lit.value();
                    if let Err(err) = cordis_permissions_contract::validate_semver_version(&val) {
                        return Err(syn::Error::new_spanned(
                            lit,
                            format!("invalid #[cordis_plugin] version `{val}`: {err}"),
                        ));
                    }
                    args.version = Some(lit);
                }
                "struct_name" => {
                    input.parse::<Token![=]>()?;
                    args.struct_name = Some(input.parse()?);
                }
                "inject" => {
                    input.parse::<Token![=]>()?;
                    let items = parse_string_array(input)?;
                    for lit in &items {
                        let val = lit.value();
                        if let Err(err) = cordis_permissions_contract::validate_identifier_256(&val)
                        {
                            return Err(syn::Error::new_spanned(
                                lit,
                                format!(
                                    "invalid #[cordis_plugin] inject identifier `{val}`: {err}"
                                ),
                            ));
                        }
                    }
                    args.inject = items;
                }
                "permissions" => {
                    input.parse::<Token![=]>()?;
                    let items = parse_string_array(input)?;
                    for lit in &items {
                        let val = lit.value();
                        if let Err(err) =
                            cordis_permissions_contract::validate_declared_permission_id(&val)
                        {
                            return Err(syn::Error::new_spanned(
                                lit,
                                format!("invalid #[cordis_plugin] permission `{val}`: {err}"),
                            ));
                        }
                    }
                    args.permissions = items;
                }
                "locales" => {
                    input.parse::<Token![=]>()?;
                    let lit: LitStr = input.parse()?;
                    let val = lit.value();
                    if let Err(err) =
                        cordis_permissions_contract::validate_relative_locales_path(&val)
                    {
                        return Err(syn::Error::new_spanned(
                            lit,
                            format!("invalid #[cordis_plugin] locales path `{val}`: {err}"),
                        ));
                    }
                    args.locales = Some(lit);
                }
                "safe_unload" => {
                    input.parse::<Token![=]>()?;
                    let lit: LitBool = input.parse()?;
                    args.safe_unload = lit.value;
                }
                "export" => {
                    if input.peek(Token![=]) {
                        input.parse::<Token![=]>()?;
                        let lit: LitBool = input.parse()?;
                        args.export = lit.value;
                    } else {
                        args.export = true;
                    }
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        key,
                        format!(
                            "unknown #[cordis_plugin] attribute `{other}`; expected one of: \
                             name, version, struct_name, inject, permissions, locales, safe_unload, export"
                        ),
                    ));
                }
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }

        Ok(args)
    }
}

fn parse_string_array(input: ParseStream<'_>) -> syn::Result<Vec<LitStr>> {
    let arr: ExprArray = input.parse()?;
    let mut out = Vec::with_capacity(arr.elems.len());
    for elem in arr.elems {
        match elem {
            Expr::Lit(expr_lit) => match expr_lit.lit {
                Lit::Str(s) => out.push(s),
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "expected string literal in array",
                    ));
                }
            },
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "expected string literal in array",
                ));
            }
        }
    }
    Ok(out)
}

pub fn expand(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = match syn::parse::<PluginArgs>(attr) {
        Ok(a) => a,
        Err(e) => return e.to_compile_error().into(),
    };
    let func = match syn::parse::<ItemFn>(item) {
        Ok(f) => f,
        Err(e) => return e.to_compile_error().into(),
    };

    let name_lit = match args.name {
        Some(n) => n,
        None => {
            return syn::Error::new_spanned(
                &func.sig.ident,
                "#[cordis_plugin] requires `name = \"...\"`",
            )
            .to_compile_error()
            .into();
        }
    };

    let inputs: Vec<&FnArg> = func.sig.inputs.iter().collect();
    if inputs.is_empty() {
        return syn::Error::new_spanned(
            &func.sig,
            "#[cordis_plugin] function must accept `(ctx: Context)` or `(ctx: Context, cfg: Config)`",
        )
        .to_compile_error()
        .into();
    }
    if inputs.len() > 2 {
        return syn::Error::new_spanned(
            &func.sig,
            "#[cordis_plugin] function accepts at most 2 arguments: `(ctx: Context)` or `(ctx: Context, cfg: Config)`",
        )
        .to_compile_error()
        .into();
    }

    let (cfg_ty, call_expr) = if inputs.len() == 1 {
        let impl_fn = format_ident!("__cordis_plugin_impl_{}", func.sig.ident);
        (quote! { () }, quote! { #impl_fn(ctx).await })
    } else {
        let second = match inputs[1] {
            FnArg::Typed(pat_ty) => &pat_ty.ty,
            FnArg::Receiver(r) => {
                return syn::Error::new_spanned(r, "#[cordis_plugin] cannot take `self`")
                    .to_compile_error()
                    .into();
            }
        };
        let impl_fn = format_ident!("__cordis_plugin_impl_{}", func.sig.ident);
        (quote! { #second }, quote! { #impl_fn(ctx, cfg).await })
    };

    // Validate first argument is not `self`.
    if let FnArg::Receiver(r) = inputs[0] {
        return syn::Error::new_spanned(r, "#[cordis_plugin] cannot take `self`")
            .to_compile_error()
            .into();
    }

    let vis = &func.vis;
    let struct_ident = args.struct_name.unwrap_or_else(|| func.sig.ident.clone());
    let impl_fn_ident = format_ident!("__cordis_plugin_impl_{}", func.sig.ident);
    let version_lit = args
        .version
        .unwrap_or_else(|| LitStr::new("0.1.0", name_lit.span()));
    let inject_lits = &args.inject;
    let perm_lits = &args.permissions;
    let locales_expr = match &args.locales {
        Some(lit) => quote! { ::core::option::Option::Some(#lit) },
        None => quote! { ::core::option::Option::None },
    };
    let safe_unload = args.safe_unload;

    let mut inner_fn = func.clone();
    inner_fn.vis = syn::Visibility::Inherited;
    inner_fn.sig.ident = impl_fn_ident;

    let (sdk, _) = crate::sdk_crate_path();
    let export_tokens = if args.export {
        quote! {
            #sdk::export_plugin!(#struct_ident);
        }
    } else {
        quote! {}
    };

    let expanded = quote! {
        #[doc(hidden)]
        #inner_fn

        #[allow(non_camel_case_types)]
        #[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::default::Default)]
        #vis struct #struct_ident;

        impl #struct_ident {
            /// Canonical plugin identifier.
            pub const NAME: &'static str = #name_lit;
            /// Plugin SemVer version string.
            pub const VERSION: &'static str = #version_lit;
            /// Declared permissions requested by this plugin.
            pub const DECLARED_PERMISSIONS: &'static [&'static str] = &[#(#perm_lits),*];
            /// Optional relative locales directory path.
            pub const LOCALES_PATH: ::core::option::Option<&'static str> = #locales_expr;
        }

        impl #sdk::CordisPluginEntry for #struct_ident {
            type Config = #cfg_ty;

            const NAME: &'static str = #name_lit;
            const VERSION: &'static str = #version_lit;
            const SAFE_UNLOAD: bool = #safe_unload;
            const INJECT: &'static [&'static str] = &[#(#inject_lits),*];
            const PERMISSIONS: &'static [&'static str] = &[#(#perm_lits),*];
            const LOCALES: ::core::option::Option<&'static str> = #locales_expr;

            fn prepare(
                cfg: Self::Config,
            ) -> ::core::result::Result<Self::Config, #sdk::ConfigError> {
                #sdk::PluginConfig::validate(&cfg)?;
                ::core::result::Result::Ok(cfg)
            }

            fn apply(
                ctx: #sdk::Context,
                cfg: Self::Config,
            ) -> #sdk::BoxFuture<'static, #sdk::PluginResult> {
                ::std::boxed::Box::pin(async move {
                    let _ = &cfg;
                    #call_expr
                })
            }
        }

        #sdk::__private::if_host_static! {
            impl #struct_ident {
                /// Validates `config` and prepares a [`#sdk::__private::cordis_core::PreparedPlugin`] for `root.spawn(...)`.
                pub fn prepare_plugin(
                    self,
                    config: #cfg_ty,
                ) -> ::core::result::Result<
                    #sdk::__private::cordis_core::PreparedPlugin,
                    #sdk::ConfigError,
                > {
                    let input = <Self as #sdk::__private::cordis_core::Plugin>::prepare(&self, config)?;
                    ::core::result::Result::Ok(#sdk::__private::cordis_core::PreparedPlugin::from_input(self, input))
                }

                /// Validates `config` and prepares a [`#sdk::__private::cordis_core::PreparedChange`] for `handle.update(...)`.
                pub fn prepare_change(
                    &self,
                    config: #cfg_ty,
                ) -> ::core::result::Result<
                    #sdk::__private::cordis_core::PreparedChange,
                    #sdk::ConfigError,
                > {
                    let input = <Self as #sdk::__private::cordis_core::Plugin>::prepare(self, config)?;
                    ::core::result::Result::Ok(#sdk::__private::cordis_core::PreparedChange::from_input::<Self>(input))
                }
            }

            impl #sdk::__private::cordis_core::Plugin for #struct_ident {
                type Config = #cfg_ty;
                type Input = #sdk::__private::parking_lot::Mutex<::core::option::Option<#cfg_ty>>;
                type PrepareError = #sdk::ConfigError;
                type ApplyError = #sdk::PluginError;

                fn name(&self) -> ::std::borrow::Cow<'_, str> {
                    ::std::borrow::Cow::Borrowed(
                        <Self as #sdk::CordisPluginEntry>::NAME,
                    )
                }

                fn inject(&self) -> #sdk::__private::cordis_core::InjectSpec {
                    ::core::iter::Iterator::fold(
                        <Self as #sdk::CordisPluginEntry>::INJECT.iter(),
                        #sdk::__private::cordis_core::InjectSpec::none(),
                        |spec, dep| spec.require(*dep),
                    )
                }

                fn prepare(
                    &self,
                    config: Self::Config,
                ) -> ::core::result::Result<Self::Input, Self::PrepareError> {
                    let prepared = <Self as #sdk::CordisPluginEntry>::prepare(config)?;
                    ::core::result::Result::Ok(
                        #sdk::__private::parking_lot::Mutex::new(::core::option::Option::Some(prepared)),
                    )
                }

                fn apply(
                    &self,
                    ctx: #sdk::__private::cordis_core::Context,
                    input: &Self::Input,
                ) -> impl ::core::future::Future<
                    Output = ::core::result::Result<(), Self::ApplyError>,
                > + ::core::marker::Send {
                    use #sdk::__private::StaticConfigFallback as _;
                    let prepared = (#sdk::__private::StaticConfigCloner::<#cfg_ty>::new()).acquire(input);
                    async move {
                        let prepared = prepared?;
                        let sdk_ctx = #sdk::Context::from_core(ctx);
                        <Self as #sdk::CordisPluginEntry>::apply(sdk_ctx, prepared).await
                    }
                }
            }
        }

        #export_tokens
    };

    expanded.into()
}
