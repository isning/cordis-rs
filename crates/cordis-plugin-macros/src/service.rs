use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::{
    Expr, ExprArray, FnArg, Ident, ItemTrait, Lit, LitBool, LitStr, Pat, ReturnType, Token,
    TraitItem, TraitItemFn, Type,
};

struct ServiceArgs {
    name: Option<LitStr>,
    service_struct: Option<Ident>,
    portable: bool,
    codecs: Vec<LitStr>,
}

impl Parse for ServiceArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self {
            name: None,
            service_struct: None,
            portable: false,
            codecs: Vec::new(),
        };
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            match key.to_string().as_str() {
                "name" => {
                    input.parse::<Token![=]>()?;
                    args.name = Some(input.parse()?);
                }
                "service_struct" => {
                    input.parse::<Token![=]>()?;
                    args.service_struct = Some(input.parse()?);
                }
                "portable" => {
                    if input.peek(Token![=]) {
                        input.parse::<Token![=]>()?;
                        let lit: LitBool = input.parse()?;
                        args.portable = lit.value;
                    } else {
                        args.portable = true;
                    }
                }
                "codecs" => {
                    input.parse::<Token![=]>()?;
                    let arr: ExprArray = input.parse()?;
                    for elem in arr.elems {
                        match elem {
                            Expr::Lit(el) => match el.lit {
                                Lit::Str(s) => args.codecs.push(s),
                                other => {
                                    return Err(syn::Error::new_spanned(
                                        other,
                                        "expected codec string literal",
                                    ));
                                }
                            },
                            other => {
                                return Err(syn::Error::new_spanned(
                                    other,
                                    "expected codec string literal",
                                ));
                            }
                        }
                    }
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        key,
                        format!(
                            "unknown #[cordis_service] attribute `{other}`; expected one of: name, portable, codecs"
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

struct ParsedMethod {
    ident: Ident,
    is_async: bool,
    arg_idents: Vec<Ident>,
    arg_types: Vec<Type>,
    ret_type: Type,
}

fn bind_elided_lifetime(ty: &Type, lt: &syn::Lifetime) -> Type {
    let mut ty = ty.clone();
    match &mut ty {
        Type::Reference(r) => {
            if r.lifetime.is_none() || r.lifetime.as_ref().is_some_and(|l| l.ident == "_") {
                r.lifetime = Some(lt.clone());
            }
            *r.elem = bind_elided_lifetime(&r.elem, lt);
        }
        Type::Tuple(t) => {
            for elem in &mut t.elems {
                *elem = bind_elided_lifetime(elem, lt);
            }
        }
        Type::Slice(s) => {
            *s.elem = bind_elided_lifetime(&s.elem, lt);
        }
        Type::Array(a) => {
            *a.elem = bind_elided_lifetime(&a.elem, lt);
        }
        Type::Paren(p) => {
            *p.elem = bind_elided_lifetime(&p.elem, lt);
        }
        Type::Group(g) => {
            *g.elem = bind_elided_lifetime(&g.elem, lt);
        }
        Type::Path(tp) => {
            for seg in &mut tp.path.segments {
                if let syn::PathArguments::AngleBracketed(ref mut ab) = seg.arguments {
                    for arg in &mut ab.args {
                        match arg {
                            syn::GenericArgument::Lifetime(l) if l.ident == "_" => {
                                *l = lt.clone();
                            }
                            syn::GenericArgument::Type(inner) => {
                                *inner = bind_elided_lifetime(inner, lt);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        _ => {}
    }
    ty
}

fn parse_method(method: &TraitItemFn) -> syn::Result<ParsedMethod> {
    if !method.sig.generics.params.is_empty() || method.sig.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &method.sig.generics,
            "#[cordis_service] methods cannot declare generic parameters or where clauses",
        ));
    }
    if let Some(cfg_attr) = method.attrs.iter().find(|a| a.path().is_ident("cfg")) {
        return Err(syn::Error::new_spanned(
            cfg_attr,
            "#[cordis_service] methods cannot use `#[cfg(...)]` attributes because they alter the service contract fingerprint",
        ));
    }
    let mut iter = method.sig.inputs.iter();
    match iter.next() {
        Some(FnArg::Receiver(r)) if r.reference.is_some() && r.mutability.is_none() => {}
        _ => {
            return Err(syn::Error::new_spanned(
                &method.sig,
                "#[cordis_service] methods must take `&self` as the first parameter",
            ));
        }
    }

    let typed_args: Vec<&syn::PatType> = iter
        .map(|arg| match arg {
            FnArg::Typed(pat_ty) => Ok(pat_ty),
            FnArg::Receiver(r) => Err(syn::Error::new_spanned(r, "unexpected receiver")),
        })
        .collect::<syn::Result<Vec<_>>>()?;

    let mut used_names: std::collections::HashSet<String> = typed_args
        .iter()
        .filter_map(|pat_ty| match pat_ty.pat.as_ref() {
            Pat::Ident(pi) => Some(pi.ident.to_string()),
            _ => None,
        })
        .collect();

    let mut arg_idents = Vec::with_capacity(typed_args.len());
    let mut arg_types = Vec::with_capacity(typed_args.len());
    for (idx, pat_ty) in typed_args.into_iter().enumerate() {
        let ident = match pat_ty.pat.as_ref() {
            Pat::Ident(pi) => pi.ident.clone(),
            _ => {
                let mut cand = format!("__cordis_arg_{idx}");
                while !used_names.insert(cand.clone()) {
                    cand.push('_');
                }
                format_ident!("{cand}")
            }
        };
        arg_idents.push(ident);
        arg_types.push((*pat_ty.ty).clone());
    }

    let ret_type = match &method.sig.output {
        ReturnType::Default => syn::parse_quote!(()),
        ReturnType::Type(_, ty) => (**ty).clone(),
    };

    Ok(ParsedMethod {
        ident: method.sig.ident.clone(),
        is_async: method.sig.asyncness.is_some(),
        arg_idents,
        arg_types,
        ret_type,
    })
}

pub fn expand(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = match syn::parse::<ServiceArgs>(attr) {
        Ok(a) => a,
        Err(e) => return e.to_compile_error().into(),
    };
    let item_trait = match syn::parse::<ItemTrait>(item) {
        Ok(t) => t,
        Err(_) => {
            return syn::Error::new(
                proc_macro2::Span::call_site(),
                "#[cordis_service] can only be applied to a trait",
            )
            .to_compile_error()
            .into();
        }
    };

    let name_lit = match args.name {
        Some(n) => n,
        None => {
            return syn::Error::new_spanned(
                &item_trait.ident,
                "#[cordis_service] requires `name = \"...\"`",
            )
            .to_compile_error()
            .into();
        }
    };

    let mut item_trait = item_trait;
    let mut methods = Vec::new();
    for item in &mut item_trait.items {
        if let TraitItem::Fn(m) = item {
            match parse_method(m) {
                Ok(pm) => {
                    if args.portable && !pm.is_async {
                        return syn::Error::new_spanned(
                            &m.sig,
                            "#[cordis_service(portable)] requires all methods to be `async fn`",
                        )
                        .to_compile_error()
                        .into();
                    }
                    if pm.is_async {
                        let ret_ty = &pm.ret_type;
                        m.sig.asyncness = None;
                        m.sig.output = syn::parse_quote!(
                            -> impl ::core::future::Future<Output = #ret_ty> + ::core::marker::Send
                        );
                        if let Some(block) = &mut m.default {
                            *block = syn::parse_quote!({ async move #block });
                        }
                    }
                    methods.push(pm);
                }
                Err(e) => return e.to_compile_error().into(),
            }
        }
    }

    let vis = &item_trait.vis;
    let trait_ident = &item_trait.ident;
    let trait_unraw = trait_ident.unraw();
    let service_ident = args
        .service_struct
        .unwrap_or_else(|| format_ident!("{trait_unraw}Service"));
    let erased_trait_ident = format_ident!("__CordisErased{trait_unraw}");
    let schema_str = {
        let normalize_ty = |ty: &Type| -> String {
            quote!(#ty)
                .to_string()
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect()
        };
        let mut s = format!("cordis.service:{}:", name_lit.value());
        for m in &methods {
            s.push_str(&m.ident.to_string());
            s.push(if m.is_async { '@' } else { '!' });
            s.push('(');
            for (idx, ty) in m.arg_types.iter().enumerate() {
                if idx > 0 {
                    s.push(',');
                }
                s.push_str(&normalize_ty(ty));
            }
            s.push_str(")->");
            s.push_str(&normalize_ty(&m.ret_type));
            s.push(';');
        }
        LitStr::new(&s, name_lit.span())
    };

    let (sdk, _) = crate::sdk_crate_path();
    let codec_mask_expr = if args.codecs.is_empty() {
        quote! { #sdk::__private::cordis_plugin_abi::v1::CodecMask::ALL }
    } else {
        let mut expr = quote! { #sdk::__private::cordis_plugin_abi::v1::CodecMask::EMPTY };
        for c in &args.codecs {
            let variant = match c.value().as_str() {
                "json" => quote! { #sdk::__private::cordis_plugin_abi::v1::WireCodec::Json },
                "cbor" => quote! { #sdk::__private::cordis_plugin_abi::v1::WireCodec::Cbor },
                "rkyv" => quote! { #sdk::__private::cordis_plugin_abi::v1::WireCodec::Rkyv },
                "postcard" => {
                    quote! { #sdk::__private::cordis_plugin_abi::v1::WireCodec::Postcard }
                }
                other => {
                    return syn::Error::new_spanned(
                        c,
                        format!("unknown codec `{other}`; expected json, cbor, rkyv, or postcard"),
                    )
                    .to_compile_error()
                    .into();
                }
            };
            expr = quote! { (#expr).union(#sdk::__private::cordis_plugin_abi::v1::CodecMask::from_codec(#variant)) };
        }
        expr
    };

    let is_pure_serde_portable = is_pure_serde_portable(args.portable, &args.codecs);

    // Object-safe erased trait for local Rust implementation.
    let lt_a: syn::Lifetime = syn::parse_quote!('a);
    let erased_methods = methods.iter().map(|m| {
        let ident = &m.ident;
        let arg_idents = &m.arg_idents;
        let arg_types = &m.arg_types;
        let ret_type = &m.ret_type;
        if m.is_async {
            let bound_arg_types: Vec<Type> = arg_types
                .iter()
                .map(|t| bind_elided_lifetime(t, &lt_a))
                .collect();
            quote! {
                fn #ident<'a>(
                    &'a self,
                    #(#arg_idents: #bound_arg_types),*
                ) -> #sdk::BoxFuture<'a, #ret_type>;
            }
        } else {
            quote! {
                fn #ident(&self, #(#arg_idents: #arg_types),*) -> #ret_type;
            }
        }
    });

    let erased_impl_methods = methods.iter().map(|m| {
        let ident = &m.ident;
        let arg_idents = &m.arg_idents;
        let arg_types = &m.arg_types;
        let ret_type = &m.ret_type;
        if m.is_async {
            let bound_arg_types: Vec<Type> = arg_types
                .iter()
                .map(|t| bind_elided_lifetime(t, &lt_a))
                .collect();
            quote! {
                fn #ident<'a>(
                    &'a self,
                    #(#arg_idents: #bound_arg_types),*
                ) -> #sdk::BoxFuture<'a, #ret_type> {
                    ::std::boxed::Box::pin(async move {
                        <__T as #trait_ident>::#ident(self, #(#arg_idents),*).await
                    })
                }
            }
        } else {
            quote! {
                fn #ident(&self, #(#arg_idents: #arg_types),*) -> #ret_type {
                    <__T as #trait_ident>::#ident(self, #(#arg_idents),*)
                }
            }
        }
    });

    // Public methods on `<TraitName>Service`.
    let public_methods = methods.iter().map(|m| {
        let ident = &m.ident;
        let method_name_str = ident.to_string();
        let arg_idents = &m.arg_idents;
        let arg_types = &m.arg_types;
        let ret_type = &m.ret_type;

        if m.is_async {
            let portable_arm = if args.portable {
                let (invoke_fn, ret_decoder_fallback, ret_decoder) = if is_pure_serde_portable {
                    (
                        quote! { invoke_async_with_serde_codecs },
                        quote! { SerdeReturnDecoderFallback },
                        quote! { SerdeReturnDecoder },
                    )
                } else {
                    (
                        quote! { invoke_async_with_codecs },
                        quote! { PortableReturnDecoderFallback },
                        quote! { PortableReturnDecoder },
                    )
                };
                quote! {
                    __Backend::Portable(__cordis_transport) => {
                        let __cordis_req_tuple = (#(#arg_idents,)*);
                        let __cordis_resp_bytes = #sdk::portable_codec::PortableTransportExt::#invoke_fn(
                            ::core::convert::AsRef::as_ref(__cordis_transport),
                            Self::SERVICE_NAME,
                            Self::CONTRACT_FINGERPRINT,
                            <Self as #sdk::CordisService>::PORTABLE_CODECS,
                            #method_name_str,
                            &__cordis_req_tuple,
                        )
                        .await;
                        match __cordis_resp_bytes {
                            ::core::result::Result::Ok((__cordis_codec, __cordis_bytes)) => {
                                use #sdk::__private::#ret_decoder_fallback as _;
                                let __cordis_ctx = __cordis_transport.host_context();
                                match (&#sdk::__private::#ret_decoder::<
                                    <#ret_type as #sdk::ServiceReturn>::Ok,
                                >::new())
                                .decode_return(__cordis_ctx.as_ref(), __cordis_codec, &__cordis_bytes)
                                {
                                    ::core::result::Result::Ok(
                                        #sdk::portable_codec::WireResult::Ok(__cordis_val),
                                    ) => <#ret_type as #sdk::ServiceReturn>::from_ok(__cordis_val),
                                    ::core::result::Result::Ok(
                                        #sdk::portable_codec::WireResult::Err(__cordis_err),
                                    ) => <#ret_type as #sdk::ServiceReturn>::from_err(__cordis_err),
                                    ::core::result::Result::Err(__cordis_err) => {
                                        <#ret_type as #sdk::ServiceReturn>::from_err(__cordis_err)
                                    }
                                }
                            }
                            ::core::result::Result::Err(__cordis_err) => {
                                <#ret_type as #sdk::ServiceReturn>::from_err(__cordis_err)
                            }
                        }
                    }
                }
            } else {
                quote! {}
            };

            quote! {
                pub async fn #ident(&self, #(#arg_idents: #arg_types),*) -> #ret_type {
                    match &self.backend {
                        __Backend::Local(__cordis_inner) => __cordis_inner.#ident(#(#arg_idents),*).await,
                        #portable_arm
                    }
                }
            }
        } else {
            quote! {
                pub fn #ident(&self, #(#arg_idents: #arg_types),*) -> #ret_type {
                    match &self.backend {
                        __Backend::Local(__cordis_inner) => __cordis_inner.#ident(#(#arg_idents),*),
                    }
                }
            }
        }
    });

    let backend_enum = if args.portable {
        quote! {
            enum __Backend {
                Local(::std::sync::Arc<dyn #erased_trait_ident>),
                Portable(::std::sync::Arc<dyn #sdk::portable_codec::PortableTransport>),
            }
        }
    } else {
        quote! {
            enum __Backend {
                Local(::std::sync::Arc<dyn #erased_trait_ident>),
            }
        }
    };

    let portable_dispatch_impl = if args.portable {
        let dispatch_arms = methods.iter().map(|m| {
            let ident = &m.ident;
            let method_name_str = ident.to_string();
            let arg_types = &m.arg_types;
            let ret_type = &m.ret_type;
            let pos_idents: Vec<syn::Ident> = (0..arg_types.len())
                .map(|i| format_ident!("__cordis_p{i}"))
                .collect();
            let decode_expr = if is_pure_serde_portable {
                quote! { #sdk::portable_codec::decode_serde_portable(codec, payload.as_slice())? }
            } else {
                quote! { #sdk::portable_codec::decode_portable(codec, &payload)? }
            };
            let (ret_encoder_fallback, ret_encoder) = if is_pure_serde_portable {
                (
                    quote! { SerdeReturnEncoderFallback },
                    quote! { SerdeReturnEncoder },
                )
            } else {
                (
                    quote! { PortableReturnEncoderFallback },
                    quote! { PortableReturnEncoder },
                )
            };
            quote! {
                #method_name_str => {
                    let (#(#pos_idents,)*): (#(#arg_types,)*) = #decode_expr;
                    let __cordis_raw = #sdk::__private::with_optional_context_caller(
                        __cordis_ctx.as_ref(),
                        inner.#ident(#(#pos_idents),*),
                    )
                    .await;
                    use #sdk::__private::#ret_encoder_fallback as _;
                    (&#sdk::__private::#ret_encoder::<
                        <#ret_type as #sdk::ServiceReturn>::Ok,
                    >::new())
                    .encode_return(
                        __cordis_ctx.as_ref(),
                        codec,
                        <#ret_type as #sdk::ServiceReturn>::into_result(__cordis_raw),
                    )
                }
            }
        });

        quote! {
            impl #sdk::portable_codec::PortableDispatch for #service_ident {
                fn codec_mask(&self) -> #sdk::__private::cordis_plugin_abi::v1::CodecMask {
                    #codec_mask_expr
                }

                fn dispatch_portable(
                    &self,
                    method: ::std::string::String,
                    codec: #sdk::__private::cordis_plugin_abi::v1::WireCodec,
                    payload: #sdk::__private::cordis_plugin_abi::bytes::AbiBytes,
                ) -> #sdk::BoxFuture<
                    'static,
                    #sdk::PluginResult<#sdk::__private::cordis_plugin_abi::bytes::AbiBytes>,
                > {
                    <Self as #sdk::portable_codec::PortableDispatch>::dispatch_portable_with_ctx(
                        self,
                        ::core::option::Option::None,
                        method,
                        codec,
                        payload,
                    )
                }

                fn dispatch_portable_with_ctx(
                    &self,
                    __cordis_ctx: ::core::option::Option<&#sdk::Context>,
                    method: ::std::string::String,
                    codec: #sdk::__private::cordis_plugin_abi::v1::WireCodec,
                    payload: #sdk::__private::cordis_plugin_abi::bytes::AbiBytes,
                ) -> #sdk::BoxFuture<
                    'static,
                    #sdk::PluginResult<#sdk::__private::cordis_plugin_abi::bytes::AbiBytes>,
                > {
                    if !<Self as #sdk::portable_codec::PortableDispatch>::codec_mask(self).contains(codec) {
                        return ::std::boxed::Box::pin(async move {
                            ::core::result::Result::Err(#sdk::PluginError::with_status(
                                #sdk::AbiStatusCode::CodecUnsupported,
                                ::std::format!(
                                    "service `{}` does not accept wire codec `{codec:?}`",
                                    Self::SERVICE_NAME,
                                ),
                            ))
                        });
                    }
                    let __cordis_ctx = __cordis_ctx.cloned();
                    match &self.backend {
                        __Backend::Local(inner) => {
                            let inner = ::std::sync::Arc::clone(inner);
                            ::std::boxed::Box::pin(async move {
                                match method.as_str() {
                                    #(#dispatch_arms,)*
                                    unknown => ::core::result::Result::Err(
                                        #sdk::PluginError::with_code(
                                            "cordis/not-found",
                                            ::std::format!("unknown portable service method `{unknown}`"),
                                        ),
                                    ),
                                }
                            })
                        }
                        __Backend::Portable(transport) => {
                            let transport = ::std::sync::Arc::clone(transport);
                            ::std::boxed::Box::pin(async move {
                                let (resp_codec, bytes) = transport
                                    .invoke_raw_async(
                                        Self::SERVICE_NAME,
                                        Self::CONTRACT_FINGERPRINT,
                                        codec,
                                        &method,
                                        payload,
                                    )
                                    .await?;
                                if resp_codec != codec {
                                    return ::core::result::Result::Err(
                                        #sdk::PluginError::with_status(
                                            #sdk::AbiStatusCode::CodecUnsupported,
                                            ::std::format!(
                                                "portable forwarding response codec mismatch: expected {codec:?}, got {resp_codec:?}"
                                            ),
                                        ),
                                    );
                                }
                                ::core::result::Result::Ok(bytes)
                            })
                        }
                    }
                }
            }
        }
    } else {
        quote! {}
    };

    let from_portable_body = if args.portable {
        quote! {
            ::core::option::Option::Some(::std::sync::Arc::new(Self {
                backend: __Backend::Portable(transport),
            }))
        }
    } else {
        quote! {
            let _ = transport;
            ::core::option::Option::None
        }
    };

    let as_portable_dispatch_body = if args.portable {
        quote! {
            ::core::option::Option::Some(self)
        }
    } else {
        quote! {
            ::core::option::Option::None
        }
    };

    // Build Clone impl cleanly without empty repetition tricks.
    let backend_clone_impl = if args.portable {
        quote! {
            impl ::core::clone::Clone for __Backend {
                fn clone(&self) -> Self {
                    match self {
                        Self::Local(arc) => Self::Local(::std::sync::Arc::clone(arc)),
                        Self::Portable(arc) => Self::Portable(::std::sync::Arc::clone(arc)),
                    }
                }
            }
        }
    } else {
        quote! {
            impl ::core::clone::Clone for __Backend {
                fn clone(&self) -> Self {
                    match self {
                        Self::Local(arc) => Self::Local(::std::sync::Arc::clone(arc)),
                    }
                }
            }
        }
    };

    // Put `__Backend` inside a private const-scoped module to avoid name collisions
    // when multiple `#[cordis_service]` traits live in the same Rust module!
    let private_mod = format_ident!("__cordis_svc_mod_{trait_unraw}");
    let final_tokens = quote! {
        #[allow(async_fn_in_trait)]
        #item_trait

        #[doc(hidden)]
        #[allow(non_snake_case)]
        mod #private_mod {
            use super::*;

            pub trait #erased_trait_ident: ::core::marker::Send + ::core::marker::Sync + 'static {
                #(#erased_methods)*
            }

            impl<__T: #trait_ident + ::core::marker::Send + ::core::marker::Sync + 'static>
                #erased_trait_ident for __T
            {
                #(#erased_impl_methods)*
            }

            pub #backend_enum

            #backend_clone_impl

            /// Generated Cordis service facade for [`#trait_ident`].
            #[derive(::core::clone::Clone)]
            pub struct #service_ident {
                pub(super) backend: __Backend,
            }

            impl #service_ident {
                /// Canonical Cordis service name.
                pub const SERVICE_NAME: &'static str = #name_lit;

                /// Deterministic structural schema fingerprint.
                pub const CONTRACT_FINGERPRINT: #sdk::__private::cordis_plugin_abi::v1::ContractFingerprint =
                    #sdk::__private::cordis_plugin_abi::v1::ContractFingerprint::from_schema(#schema_str);

                /// Wraps a concrete implementation of [`#trait_ident`] into this service facade.
                pub fn new<__T: #trait_ident + ::core::marker::Send + ::core::marker::Sync + 'static>(
                    inner: __T,
                ) -> Self {
                    Self {
                        backend: __Backend::Local(::std::sync::Arc::new(inner)),
                    }
                }

                #(#public_methods)*
            }

            #portable_dispatch_impl

            impl #sdk::CordisService for #service_ident {
                const SERVICE_NAME: &'static str = Self::SERVICE_NAME;
                const CONTRACT_FINGERPRINT: #sdk::__private::cordis_plugin_abi::v1::ContractFingerprint =
                    Self::CONTRACT_FINGERPRINT;
                const PORTABLE_CODECS: #sdk::__private::cordis_plugin_abi::v1::CodecMask = #codec_mask_expr;

                fn from_portable(
                    transport: ::std::sync::Arc<
                        dyn #sdk::portable_codec::PortableTransport,
                    >,
                ) -> ::core::option::Option<::std::sync::Arc<Self>> {
                    #from_portable_body
                }

                fn as_portable_dispatch(
                    &self,
                ) -> ::core::option::Option<
                    &dyn #sdk::portable_codec::PortableDispatch,
                > {
                    #as_portable_dispatch_body
                }
            }

            #sdk::__private::if_host_static! {
                impl #sdk::__private::cordis_core::Service for #service_ident {
                    const NAME: &'static str = #name_lit;
                }
            }
        }

        #vis use #private_mod::#service_ident;
    };

    final_tokens.into()
}

fn is_pure_serde_portable(portable: bool, codecs: &[LitStr]) -> bool {
    portable && !codecs.is_empty() && !codecs.iter().any(|c| c.value() == "rkyv")
}

#[cfg(test)]
mod tests {
    use super::is_pure_serde_portable;
    use proc_macro2::Span;
    use syn::LitStr;

    fn lits(items: &[&str]) -> Vec<LitStr> {
        items
            .iter()
            .map(|s| LitStr::new(s, Span::call_site()))
            .collect()
    }

    #[test]
    fn pure_serde_detection_truth_table() {
        assert!(!is_pure_serde_portable(false, &[]));
        assert!(!is_pure_serde_portable(false, &lits(&["json"])));
        assert!(!is_pure_serde_portable(true, &[]));
        assert!(!is_pure_serde_portable(true, &lits(&["rkyv"])));
        assert!(!is_pure_serde_portable(
            true,
            &lits(&["json", "cbor", "rkyv"])
        ));
        assert!(is_pure_serde_portable(true, &lits(&["json"])));
        assert!(is_pure_serde_portable(true, &lits(&["json", "cbor"])));
        assert!(is_pure_serde_portable(
            true,
            &lits(&["json", "cbor", "postcard"])
        ));
    }
}
