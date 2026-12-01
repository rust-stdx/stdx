//! Derive macros for the `cbor` crate.
//!
//! `#[derive(Encode, Decode)]` generates the `cbor::Encode` and
//! `cbor::Decode` implementations.
//!
//! Structs use a text-key map by default. `#[cbor(array)]` selects a
//! positional array and `#[cbor(key = N)]` selects an integer-keyed map.
//! Enums use external tagging by default; `#[cbor(array)]`
//! uses a flat `[variant_index, fields...]` array, `#[cbor(index_only)]`
//! encodes the variant index as an integer, and `#[cbor(tagged)]` encodes
//! `[variant_index, {field_key: value, ...}]` (the legacy map-enum shape).
//!
//! See the `cbor` crate documentation for the full attribute list.

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote};
use syn::{
    Attribute, Data, DataEnum, DataStruct, DeriveInput, Expr, ExprLit, ExprUnary, Field, Fields, GenericParam, Ident,
    Lit, LitInt, LitStr, Path, Token, Type, UnOp, WherePredicate,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
    spanned::Spanned,
    visit::Visit,
};

/// Derive `cbor::Encode`.
///
/// Structs use a text-key map by default. Container attributes:
///
/// - `#[cbor(array)]` — positional array
/// - `#[cbor(map)]` — text-key map (the default)
/// - `#[cbor(tagged)]` — enums only: `[variant_index, {field_key: value}]`
/// - `#[cbor(tag = N)]` / `#[cbor(tag_optional)]` — wrap in a tag
/// - `#[cbor(transparent)]` — use the single field's encoding
/// - `#[cbor(rename_all = "...")]` — rename text keys
/// - `#[cbor(declaration_order)]` — keep declaration order instead of
///   canonical key order
/// - `#[cbor(deny_unknown_fields)]` — reject unknown map keys
/// - `#[cbor(bound = "...")]` / `#[cbor(crate = "...")]`
/// - `#[cbor(encode_only)]` / `#[cbor(decode_only)]`
/// - `#[cbor(index_only)]` — enums only
///
/// Field and variant attributes:
///
/// - `#[cbor(key = N)]` — integer map key. On a named field of a map or
///   tagged enum variant, switches that field map to integer keys; every
///   non-skipped field must then have a key.
/// - `#[cbor(index = N)]` — explicit array position or variant index. Only
///   supported by array structs and by array, `index_only` and tagged enums.
/// - `#[cbor(rename = "...")]` — text key; rejected where integer keys or
///   positions are used.
/// - `#[cbor(skip)]`, `#[cbor(default)]`, `#[cbor(default = "path")]`
/// - `#[cbor(skip_if_none)]`, `#[cbor(skip_if = "path")]` — only supported
///   on map fields and tagged fields
/// - `#[cbor(bytes)]` — encode `Vec<u8>`/`&[u8]` as a byte string
/// - `#[cbor(with = "module")]`, `#[cbor(encode_with = "...")]`,
///   `#[cbor(decode_with = "...")]`
/// - `#[cbor(borrow)]` — borrow from the decoder input
///
/// Enums use external tagging by default. Use
/// `#[cbor(array)]` for `[variant_index, fields...]`, `#[cbor(index_only)]`
/// for an integer index, `#[cbor(tagged)]` for `[variant_index, {field_key:
/// value, ...}]`, or `#[cbor(key = N)]` on variants for an integer-keyed map.
///
/// Named fields of map-mode variants use text keys by default. If any field
/// has `#[cbor(key = N)]`, the variant payload becomes an integer-keyed map
/// and every non-skipped field must have a key. Map keys are emitted in
/// canonical order unless `#[cbor(declaration_order)]` is set. `skip`,
/// `skip_if_none` and `skip_if` are supported on named map fields; tuple
/// variant payloads are positional arrays where `skip` emits `null`.
///
/// Attributes that have no meaning for an enum representation are rejected
/// at compile time rather than being silently ignored.
#[proc_macro_derive(Encode, attributes(cbor))]
pub fn derive_encode(input: TokenStream) -> TokenStream {
    match expand(input.into(), Direction::Encode) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

/// Derive `cbor::Decode`.
///
/// This accepts the same attributes as [`derive@Encode`].
#[proc_macro_derive(Decode, attributes(cbor))]
pub fn derive_decode(input: TokenStream) -> TokenStream {
    match expand(input.into(), Direction::Decode) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Encode,
    Decode,
}

#[derive(Default)]
struct ContainerAttrs {
    map: bool,
    array: bool,
    tagged: bool,
    tag: Option<u64>,
    tag_optional: bool,
    transparent: bool,
    rename_all: Option<RenameRule>,
    declaration_order: bool,
    index_only: bool,
    encode_only: bool,
    decode_only: bool,
    deny_unknown_fields: bool,
    krate: Option<Path>,
    bound: Option<String>,
}

#[derive(Default, Clone)]
struct FieldAttrs {
    key: Option<i64>,
    index: Option<usize>,
    rename: Option<String>,
    skip: bool,
    default: Option<Option<Path>>,
    skip_if_none: bool,
    skip_if: Option<Path>,
    borrow: bool,
    bytes: bool,
    with: Option<Path>,
    encode_with: Option<Path>,
    decode_with: Option<Path>,
}

#[derive(Clone, Copy)]
enum RenameRule {
    Lower,
    Upper,
    Pascal,
    Camel,
    Snake,
    ScreamingSnake,
    Kebab,
    ScreamingKebab,
}

impl RenameRule {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "lowercase" => RenameRule::Lower,
            "UPPERCASE" => RenameRule::Upper,
            "PascalCase" => RenameRule::Pascal,
            "camelCase" => RenameRule::Camel,
            "snake_case" => RenameRule::Snake,
            "SCREAMING_SNAKE_CASE" => RenameRule::ScreamingSnake,
            "kebab-case" => RenameRule::Kebab,
            "SCREAMING-KEBAB-CASE" => RenameRule::ScreamingKebab,
            _ => return None,
        })
    }

    fn apply(self, name: &str) -> String {
        let words = split_words(name);
        match self {
            RenameRule::Lower => words.concat().to_lowercase(),
            RenameRule::Upper => words.concat().to_uppercase(),
            RenameRule::Pascal => words.iter().map(|w| capitalize(w)).collect(),
            RenameRule::Camel => {
                let mut iter = words.iter();
                let mut out = iter.next().map(|w| w.to_lowercase()).unwrap_or_default();
                for word in iter {
                    out.push_str(&capitalize(word));
                }
                out
            }
            RenameRule::Snake => words.join("_").to_lowercase(),
            RenameRule::ScreamingSnake => words.join("_").to_uppercase(),
            RenameRule::Kebab => words.join("-").to_lowercase(),
            RenameRule::ScreamingKebab => words.join("-").to_uppercase(),
        }
    }
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn split_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for c in name.chars() {
        if c == '_' || c == '-' {
            if !current.is_empty() {
                words.push(core::mem::take(&mut current));
            }
            previous_lower = false;
        } else if c.is_uppercase() && previous_lower {
            if !current.is_empty() {
                words.push(core::mem::take(&mut current));
            }
            current.push(c);
            previous_lower = false;
        } else {
            current.push(c);
            previous_lower = c.is_lowercase() || c.is_ascii_digit();
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn parse_container(attrs: &[Attribute]) -> syn::Result<ContainerAttrs> {
    let mut out = ContainerAttrs::default();
    for attr in attrs {
        if !attr.path().is_ident("cbor") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("map") {
                out.map = true;
            } else if meta.path.is_ident("array") {
                out.array = true;
            } else if meta.path.is_ident("tagged") {
                out.tagged = true;
            } else if meta.path.is_ident("transparent") {
                out.transparent = true;
            } else if meta.path.is_ident("declaration_order") {
                out.declaration_order = true;
            } else if meta.path.is_ident("index_only") {
                out.index_only = true;
            } else if meta.path.is_ident("encode_only") {
                out.encode_only = true;
            } else if meta.path.is_ident("decode_only") {
                out.decode_only = true;
            } else if meta.path.is_ident("deny_unknown_fields") {
                out.deny_unknown_fields = true;
            } else if meta.path.is_ident("tag_optional") {
                out.tag_optional = true;
            } else if meta.path.is_ident("tag") {
                out.tag = Some(parse_u64(meta.value()?)?);
            } else if meta.path.is_ident("rename_all") {
                let value: LitStr = meta.value()?.parse()?;
                out.rename_all = Some(
                    RenameRule::parse(&value.value())
                        .ok_or_else(|| syn::Error::new(value.span(), "unknown rename_all rule"))?,
                );
            } else if meta.path.is_ident("crate") {
                let value: LitStr = meta.value()?.parse()?;
                out.krate = Some(
                    syn::parse_str(&value.value())
                        .map_err(|e| syn::Error::new(value.span(), format!("invalid crate path: {e}")))?,
                );
            } else if meta.path.is_ident("bound") {
                let value: LitStr = meta.value()?.parse()?;
                out.bound = Some(value.value());
            } else {
                return Err(meta.error("unknown cbor container attribute"));
            }
            Ok(())
        })?;
    }
    Ok(out)
}

fn parse_field(attrs: &[Attribute]) -> syn::Result<FieldAttrs> {
    let mut out = FieldAttrs::default();
    for attr in attrs {
        if !attr.path().is_ident("cbor") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") {
                out.skip = true;
            } else if meta.path.is_ident("borrow") {
                out.borrow = true;
            } else if meta.path.is_ident("bytes") {
                out.bytes = true;
            } else if meta.path.is_ident("skip_if_none") {
                out.skip_if_none = true;
            } else if meta.path.is_ident("key") {
                out.key = Some(parse_i64(meta.value()?)?);
            } else if meta.path.is_ident("index") {
                out.index = Some(parse_usize(meta.value()?)?);
            } else if meta.path.is_ident("rename") {
                let value: LitStr = meta.value()?.parse()?;
                out.rename = Some(value.value());
            } else if meta.path.is_ident("default") {
                if meta.input.peek(Token![=]) {
                    let value: LitStr = meta.value()?.parse()?;
                    out.default =
                        Some(Some(syn::parse_str(&value.value()).map_err(|e| {
                            syn::Error::new(value.span(), format!("invalid default path: {e}"))
                        })?));
                } else {
                    out.default = Some(None);
                }
            } else if meta.path.is_ident("skip_if") {
                let value: LitStr = meta.value()?.parse()?;
                out.skip_if = Some(
                    syn::parse_str(&value.value())
                        .map_err(|e| syn::Error::new(value.span(), format!("invalid skip_if path: {e}")))?,
                );
            } else if meta.path.is_ident("with") {
                let value: LitStr = meta.value()?.parse()?;
                out.with = Some(
                    syn::parse_str(&value.value())
                        .map_err(|e| syn::Error::new(value.span(), format!("invalid with path: {e}")))?,
                );
            } else if meta.path.is_ident("encode_with") {
                let value: LitStr = meta.value()?.parse()?;
                out.encode_with = Some(
                    syn::parse_str(&value.value())
                        .map_err(|e| syn::Error::new(value.span(), format!("invalid encode_with path: {e}")))?,
                );
            } else if meta.path.is_ident("decode_with") {
                let value: LitStr = meta.value()?.parse()?;
                out.decode_with = Some(
                    syn::parse_str(&value.value())
                        .map_err(|e| syn::Error::new(value.span(), format!("invalid decode_with path: {e}")))?,
                );
            } else {
                return Err(meta.error("unknown cbor field attribute"));
            }
            Ok(())
        })?;
    }
    Ok(out)
}

fn parse_u64(input: ParseStream) -> syn::Result<u64> {
    let value: LitInt = input.parse()?;
    value.base10_parse()
}

fn parse_usize(input: ParseStream) -> syn::Result<usize> {
    let value: LitInt = input.parse()?;
    value.base10_parse()
}

fn parse_i64(input: ParseStream) -> syn::Result<i64> {
    let expr: Expr = input.parse()?;
    match expr {
        Expr::Lit(ExprLit {
            lit: Lit::Int(value), ..
        }) => value.base10_parse(),
        Expr::Unary(ExprUnary {
            op: UnOp::Neg(_),
            expr,
            ..
        }) => match *expr {
            Expr::Lit(ExprLit {
                lit: Lit::Int(value), ..
            }) => Ok(-value.base10_parse::<i64>()?),
            other => Err(syn::Error::new(other.span(), "expected an integer")),
        },
        other => Err(syn::Error::new(other.span(), "expected an integer")),
    }
}

fn expand(input: TokenStream2, direction: Direction) -> syn::Result<TokenStream2> {
    let input: DeriveInput = syn::parse2(input)?;
    let container = parse_container(&input.attrs)?;
    if direction == Direction::Encode && container.decode_only {
        return Ok(TokenStream2::new());
    }
    if direction == Direction::Decode && container.encode_only {
        return Ok(TokenStream2::new());
    }
    validate_borrowed_byte_slices(&input, direction)?;
    if container.map && container.array {
        return Err(syn::Error::new(input.ident.span(), "`map` and `array` are mutually exclusive"));
    }
    if container.tagged {
        if container.index_only || container.array || container.map {
            return Err(syn::Error::new(
                input.ident.span(),
                "`tagged` cannot be combined with `map`, `array` or `index_only`",
            ));
        }
        if !matches!(input.data, Data::Enum(_)) {
            return Err(syn::Error::new(input.ident.span(), "`tagged` requires an enum"));
        }
    }
    if container.index_only && !matches!(input.data, Data::Enum(_)) {
        return Err(syn::Error::new(input.ident.span(), "`index_only` requires an enum"));
    }
    if container.transparent {
        if container.map || container.array {
            return Err(syn::Error::new(
                input.ident.span(),
                "`transparent` cannot be combined with `map` or `array`",
            ));
        }
        return expand_transparent(&input, &container, direction);
    }
    match &input.data {
        Data::Struct(data) => expand_struct(&input, &container, data, direction),
        Data::Enum(data) => expand_enum(&input, &container, data, direction),
        Data::Union(_) => Err(syn::Error::new(input.ident.span(), "unions are not supported; use a struct")),
    }
}

fn expand_transparent(
    input: &DeriveInput,
    container: &ContainerAttrs,
    direction: Direction,
) -> syn::Result<TokenStream2> {
    let data = match &input.data {
        Data::Struct(data) => data,
        _ => return Err(syn::Error::new(input.ident.span(), "`transparent` requires a struct")),
    };
    if data.fields.len() != 1 {
        return Err(syn::Error::new(input.ident.span(), "`transparent` requires exactly one field"));
    }
    let field = data.fields.iter().next().unwrap();
    let field_attrs = parse_field(&field.attrs)?;
    if field_attrs.skip {
        return Err(syn::Error::new(field.span(), "a transparent field cannot be skipped"));
    }
    let field_ident = field.ident.as_ref();
    let krate = krate(container);
    let tag_write = container.tag.map(|tag| quote!(e.tag(#tag)?;));
    let tag_read = tag_check(container, &krate);
    let name = &input.ident;

    match direction {
        Direction::Encode => {
            let (impl_generics, ty_generics, where_clause) = encode_generics(input, container, &krate);
            let access = match field_ident {
                Some(ident) => quote!(self.#ident),
                None => quote!(self.0),
            };
            let encode_expr = encode_field_expr(&krate, &field.ty, &field_attrs, &quote!(&#access), direction)?;
            Ok(quote! {
                impl #impl_generics #krate::Encode for #name #ty_generics #where_clause {
                    #[inline]
                    fn encode<W: #krate::Write>(&self, e: &mut #krate::Encoder<W>)
                        -> ::core::result::Result<(), W::Error>
                    {
                        #tag_write
                        #encode_expr
                        Ok(())
                    }
                }
            })
        }
        Direction::Decode => {
            let (impl_generics, ty_generics, where_clause) = decode_generics(input, container, &krate)?;
            let lifetime = decode_lifetime(input);
            let decode_expr = decode_field_expr(&krate, &field.ty, &field_attrs, direction)?;
            let construct = match field_ident {
                Some(ident) => quote!(Self { #ident: value }),
                None => quote!(Self(value)),
            };
            Ok(quote! {
                impl #impl_generics #krate::Decode<#lifetime> for #name #ty_generics #where_clause {
                    #[inline]
                    fn decode(d: &mut #krate::Decoder<#lifetime>)
                        -> #krate::Result<Self>
                    {
                        #tag_read
                        d.enter_depth()?;
                        let result = (|| {
                            let value = #decode_expr;
                            Ok(#construct)
                        })();
                        d.leave_depth();
                        result
                    }
                }
            })
        }
    }
}

fn expand_struct(
    input: &DeriveInput,
    container: &ContainerAttrs,
    data: &DataStruct,
    direction: Direction,
) -> syn::Result<TokenStream2> {
    let fields = struct_fields(data)?;
    let array = container.array;
    let has_key = fields.iter().any(|f| f.attrs.key.is_some());
    if array && has_key {
        return Err(syn::Error::new(input.ident.span(), "`array` cannot be combined with `key`"));
    }
    if array {
        if container.rename_all.is_some() {
            return Err(syn::Error::new(
                input.ident.span(),
                "`rename_all` has no effect on array structs",
            ));
        }
        if container.declaration_order {
            return Err(syn::Error::new(
                input.ident.span(),
                "`declaration_order` has no effect on array structs",
            ));
        }
        if container.deny_unknown_fields {
            return Err(syn::Error::new(
                input.ident.span(),
                "`deny_unknown_fields` has no effect on array structs",
            ));
        }
        for field in &fields {
            if field.attrs.skip_if_none || field.attrs.skip_if.is_some() {
                return Err(syn::Error::new(
                    field.span,
                    "conditional omission is not supported for array structs; use Option or #[cbor(skip)]",
                ));
            }
            if field.attrs.rename.is_some() {
                return Err(syn::Error::new(field.span, "`rename` is not supported on array struct fields"));
            }
        }
    } else {
        if has_key && container.rename_all.is_some() {
            return Err(syn::Error::new(
                input.ident.span(),
                "`rename_all` has no effect on integer-keyed structs",
            ));
        }
        if let Some(field) = fields.iter().find(|field| field.attrs.index.is_some()) {
            return Err(syn::Error::new(field.span, "`index` is only supported on array struct fields"));
        }
    }
    if !array && data.fields.iter().any(|f| f.ident.is_none()) && !has_key {
        return Err(syn::Error::new(
            input.ident.span(),
            "tuple structs need `#[cbor(array)]` or integer `#[cbor(key = N)]`",
        ));
    }
    if array {
        expand_struct_array(input, container, &fields, direction)
    } else {
        expand_struct_map(input, container, &fields, direction)
    }
}

/// Emit a complete map body for `fields` and `keys`.
///
/// `access` returns an expression of type `&T` for each field. The result is
/// `let mut __len ...; e.map(__len)?; ...`, so callers that need a nested map
/// can emit the outer envelope themselves.
fn encode_map_fields(
    container: &ContainerAttrs,
    fields: &[FieldInfo],
    keys: &[WireKey],
    krate: &Path,
    direction: Direction,
    access: impl Fn(&FieldInfo) -> TokenStream2,
) -> syn::Result<TokenStream2> {
    let mut len_terms = Vec::new();
    for (field, _) in fields.iter().zip(keys.iter()) {
        if field.attrs.skip {
            continue;
        }
        len_terms.push(1usize);
    }
    let base_len = len_terms.len();
    let mut len_adjust = Vec::new();
    let mut body = Vec::new();
    let order = key_order(keys, container.declaration_order);
    for &index in &order {
        let field = &fields[index];
        let key = &keys[index];
        if field.attrs.skip {
            let value = access(field);
            body.push(quote!(let _ = #value;));
            continue;
        }
        let value = access(field);
        let key_write = keys_write(krate, key)?;
        if field.attrs.skip_if_none {
            len_adjust.push(quote! {
                if (#value).is_none() { __len -= 1; }
            });
            let value_ty = option_inner(&field.ty).unwrap_or(&field.ty);
            let encode_expr = encode_field_expr(krate, value_ty, &field.attrs, &quote!(__value), direction)?;
            body.push(quote! {
                if let ::core::option::Option::Some(__value) = #value {
                    #key_write
                    #encode_expr
                }
            });
        } else if let Some(pred) = &field.attrs.skip_if {
            let encode_expr = encode_field_expr(krate, &field.ty, &field.attrs, &value, direction)?;
            len_adjust.push(quote! {
                if #pred(#value) { __len -= 1; }
            });
            body.push(quote! {
                if !#pred(#value) {
                    #key_write
                    #encode_expr
                }
            });
        } else {
            let encode_expr = encode_field_expr(krate, &field.ty, &field.attrs, &value, direction)?;
            body.push(quote! {
                #key_write
                #encode_expr
            });
        }
    }
    Ok(quote! {
        let mut __len: usize = #base_len;
        #(#len_adjust)*
        e.map(__len)?;
        #(#body)*
    })
}

/// Emit a complete map decode body for `fields` and `keys`.
///
/// `ident` returns the local `Option<T>` binding for a field and `construct`
/// must be an expression that returns `cbor::Result<Self>` (usually `Ok(...)`).
fn decode_map_fields(
    container: &ContainerAttrs,
    fields: &[FieldInfo],
    keys: &[WireKey],
    krate: &Path,
    construct: TokenStream2,
    ident: impl Fn(&FieldInfo, usize) -> Ident,
) -> syn::Result<TokenStream2> {
    let mut declarations = Vec::new();
    let mut arms = Vec::new();
    let small = fields.len() <= 128;
    if small {
        declarations.push(quote!(let mut __seen: u128 = 0u128;));
    } else {
        let n = fields.len();
        declarations.push(quote!(let mut __seen = [false; #n];));
    }
    let has_key = keys.iter().any(|key| matches!(key, WireKey::Int(_)));
    let all_non_negative = keys.iter().all(|key| match key {
        WireKey::Int(value) => *value >= 0,
        _ => true,
    });
    for (index, (field, key)) in fields.iter().zip(keys.iter()).enumerate() {
        let binding = ident(field, index);
        let ty = &field.ty;
        declarations.push(quote!(let mut #binding: ::core::option::Option<#ty> = ::core::option::Option::None;));
        if field.attrs.skip {
            continue;
        }
        let key_match = key_match(krate, key, !all_non_negative)?;
        let decode_expr = decode_field_expr(krate, &field.ty, &field.attrs, Direction::Decode)?;
        let seen_check = if small {
            let flag = quote!(1u128 << #index);
            quote! {
                if __seen & #flag != 0 { return Err(#krate::Error::duplicate_key().at(__start)); }
                __seen |= #flag;
            }
        } else {
            quote! {
                if __seen[#index] { return Err(#krate::Error::duplicate_key().at(__start)); }
                __seen[#index] = true;
            }
        };
        arms.push(quote! {
            #key_match => {
                #seen_check
                #binding = ::core::option::Option::Some(#decode_expr);
            }
        });
    }
    let key_read = if has_key && all_non_negative {
        quote!(let __key = d.u64()?;)
    } else if has_key {
        quote!(let __key = d.i64()?;)
    } else {
        quote!(let __key = d.text()?;)
    };
    let unknown_arm = if container.deny_unknown_fields {
        quote!(_ => { return Err(#krate::Error::message("unknown field").at(d.position())); })
    } else {
        quote!(_ => { d.skip()?; })
    };
    Ok(quote! {
        #(#declarations)*
        match d.map()? {
            ::core::option::Option::Some(__len) => {
                for _ in 0..__len {
                    #key_read
                    match __key {
                        #(#arms)*
                        #unknown_arm
                    }
                }
            }
            ::core::option::Option::None => loop {
                if d.is_break() { d.read_break()?; break; }
                #key_read
                match __key {
                    #(#arms)*
                    #unknown_arm
                }
            }
        }
        #construct
    })
}

fn expand_struct_map(
    input: &DeriveInput,
    container: &ContainerAttrs,
    fields: &[FieldInfo],
    direction: Direction,
) -> syn::Result<TokenStream2> {
    let krate = krate(container);
    let name = &input.ident;
    let keys = map_keys(container, fields)?;
    let tag_write = container.tag.map(|tag| quote!(e.tag(#tag)?;));
    let tag_read = tag_check(container, &krate);

    match direction {
        Direction::Encode => {
            let (impl_generics, ty_generics, where_clause) = encode_generics(input, container, &krate);
            let map = encode_map_fields(container, fields, &keys, &krate, direction, |field| {
                let access = field_access(field);
                quote!(&#access)
            })?;
            Ok(quote! {
                impl #impl_generics #krate::Encode for #name #ty_generics #where_clause {
                    fn encode<W: #krate::Write>(&self, e: &mut #krate::Encoder<W>)
                        -> ::core::result::Result<(), W::Error>
                    {
                        #tag_write
                        #map
                        Ok(())
                    }
                }
            })
        }
        Direction::Decode => {
            let (impl_generics, ty_generics, where_clause) = decode_generics(input, container, &krate)?;
            let lifetime = decode_lifetime(input);
            let construct = struct_construct(fields, container, &krate)?;
            let body = decode_map_fields(container, fields, &keys, &krate, quote!(Ok(#construct)), |field, index| {
                field_ident(field, index)
            })?;
            Ok(quote! {
                impl #impl_generics #krate::Decode<#lifetime> for #name #ty_generics #where_clause {
                    fn decode(d: &mut #krate::Decoder<#lifetime>) -> #krate::Result<Self> {
                        #tag_read
                        d.enter_depth()?;
                        let result = (|| {
                            let __start = d.position();
                            #body
                        })();
                        d.leave_depth();
                        result
                    }
                }
            })
        }
    }
}

fn expand_struct_array(
    input: &DeriveInput,
    container: &ContainerAttrs,
    fields: &[FieldInfo],
    direction: Direction,
) -> syn::Result<TokenStream2> {
    let krate = krate(container);
    let name = &input.ident;
    let indices = array_indices(fields)?;
    let max_index = indices.iter().copied().max().map(|i| i + 1).unwrap_or(0);
    let tag_write = container.tag.map(|tag| quote!(e.tag(#tag)?;));
    let tag_read = tag_check(container, &krate);

    match direction {
        Direction::Encode => {
            let (impl_generics, ty_generics, where_clause) = encode_generics(input, container, &krate);
            let mut body = Vec::new();
            for index in 0..max_index {
                if let Some(field_index) = indices.iter().position(|&i| i == index) {
                    let field = &fields[field_index];
                    if field.attrs.skip {
                        body.push(quote!(e.null()?;));
                    } else {
                        let access = field_access(field);
                        let encode_expr =
                            encode_field_expr(&krate, &field.ty, &field.attrs, &quote!(&#access), direction)?;
                        body.push(encode_expr);
                    }
                } else {
                    body.push(quote!(e.null()?;));
                }
            }
            Ok(quote! {
                impl #impl_generics #krate::Encode for #name #ty_generics #where_clause {
                    fn encode<W: #krate::Write>(&self, e: &mut #krate::Encoder<W>)
                        -> ::core::result::Result<(), W::Error>
                    {
                        #tag_write
                        e.array(#max_index)?;
                        #(#body)*
                        Ok(())
                    }
                }
            })
        }
        Direction::Decode => {
            let (impl_generics, ty_generics, where_clause) = decode_generics(input, container, &krate)?;
            let lifetime = decode_lifetime(input);
            let mut declarations = Vec::new();
            let mut decode_arms = Vec::new();
            for (index, field) in fields.iter().enumerate() {
                let ident = field_ident(field, index);
                let ty = &field.ty;
                declarations.push(quote!(let mut #ident: ::core::option::Option<#ty> = ::core::option::Option::None;));
                let wire = indices[index];
                if field.attrs.skip {
                    decode_arms.push(quote! {
                        #wire => { d.skip()?; }
                    });
                } else {
                    let decode_expr = decode_field_expr(&krate, &field.ty, &field.attrs, direction)?;
                    decode_arms.push(quote! {
                        #wire => { #ident = ::core::option::Option::Some(#decode_expr); }
                    });
                }
            }
            let construct = struct_construct(fields, container, &krate)?;
            Ok(quote! {
                impl #impl_generics #krate::Decode<#lifetime> for #name #ty_generics #where_clause {
                    fn decode(d: &mut #krate::Decoder<#lifetime>) -> #krate::Result<Self> {
                        #tag_read
                        d.enter_depth()?;
                        let result = (|| {
                            let __start = d.position();
                            #(#declarations)*
                            let mut __index: usize = 0;
                            match d.array()? {
                                ::core::option::Option::Some(__len) => {
                                    for _ in 0..__len {
                                        match __index {
                                            #(#decode_arms)*
                                            _ => { d.skip()?; }
                                        }
                                        __index += 1;
                                    }
                                }
                                ::core::option::Option::None => loop {
                                    if d.is_break() { d.read_break()?; break; }
                                    match __index {
                                        #(#decode_arms)*
                                        _ => { d.skip()?; }
                                    }
                                    __index += 1;
                                }
                            }
                            Ok(#construct)
                        })();
                        d.leave_depth();
                        result
                    }
                }
            })
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EnumMode {
    ExternalMap,
    IntMap,
    Array,
    IndexOnly,
    Tagged,
}

fn expand_enum(
    input: &DeriveInput,
    container: &ContainerAttrs,
    data: &DataEnum,
    direction: Direction,
) -> syn::Result<TokenStream2> {
    let krate = krate(container);
    let variants = enum_variants(data)?;
    let has_key = variants.iter().any(|v| v.attrs.key.is_some());
    let tag_write = container.tag.map(|tag| quote!(e.tag(#tag)?;));
    let tag_read = tag_check(container, &krate);

    if container.index_only && (container.array || container.map || container.tagged) {
        return Err(syn::Error::new(
            input.ident.span(),
            "`index_only` cannot be combined with `map`, `array` or `tagged`",
        ));
    }

    let mode = if container.index_only {
        EnumMode::IndexOnly
    } else if container.tagged {
        EnumMode::Tagged
    } else if container.array {
        EnumMode::Array
    } else if has_key {
        EnumMode::IntMap
    } else {
        EnumMode::ExternalMap
    };
    validate_enum_attributes(container, &variants, mode)?;

    if container.index_only {
        return expand_enum_index_only(input, container, &variants, direction, &krate, &tag_write, &tag_read);
    }

    if container.tagged {
        return expand_enum_tagged(input, container, &variants, direction, &krate, &tag_write, &tag_read);
    }

    if container.array {
        return expand_enum_array(input, container, &variants, direction, &krate, &tag_write, &tag_read);
    }

    expand_enum_map(input, container, &variants, direction, &krate, &tag_write, &tag_read, has_key)
}

/// Reject attributes that would otherwise be silently ignored by an enum
/// representation.
fn validate_enum_attributes(container: &ContainerAttrs, variants: &[VariantInfo], mode: EnumMode) -> syn::Result<()> {
    if container.rename_all.is_some() && !enum_has_text_keys(variants, mode)? {
        let span = variants.first().map(|v| v.span);
        let error = syn::Error::new(
            span.unwrap_or_else(Span::call_site),
            "`rename_all` has no effect on this enum representation",
        );
        return Err(error);
    }
    if container.declaration_order && matches!(mode, EnumMode::Array | EnumMode::IndexOnly) {
        let span = variants.first().map(|v| v.span);
        let error = syn::Error::new(
            span.unwrap_or_else(Span::call_site),
            "`declaration_order` is only supported by map and tagged enums",
        );
        return Err(error);
    }
    if container.deny_unknown_fields && matches!(mode, EnumMode::Array | EnumMode::IndexOnly) {
        let span = variants.first().map(|v| v.span);
        let error = syn::Error::new(
            span.unwrap_or_else(Span::call_site),
            "`deny_unknown_fields` is only supported by map and tagged enums",
        );
        return Err(error);
    }

    for variant in variants {
        validate_variant_attributes(&variant.attrs, variant.span, mode)?;
        let fields = field_infos(&variant.fields)?;
        let variant_has_key = fields.iter().any(|field| field.attrs.key.is_some());
        let named = matches!(variant.fields, Fields::Named(_));
        let single = matches!(&variant.fields, Fields::Unnamed(fields) if fields.unnamed.len() == 1);
        for field in &fields {
            validate_enum_field_attributes(&field.attrs, field.span, mode, named, single, variant_has_key)?;
        }
    }
    Ok(())
}

fn enum_has_text_keys(variants: &[VariantInfo], mode: EnumMode) -> syn::Result<bool> {
    Ok(match mode {
        EnumMode::ExternalMap => true,
        EnumMode::IntMap => {
            let mut found = false;
            for variant in variants {
                if !matches!(variant.fields, Fields::Named(_)) {
                    continue;
                }
                for field in field_infos(&variant.fields)? {
                    if !field.attrs.skip && field.attrs.key.is_none() {
                        found = true;
                        break;
                    }
                }
            }
            found
        }
        EnumMode::Array | EnumMode::IndexOnly | EnumMode::Tagged => false,
    })
}

fn validate_variant_attributes(attrs: &FieldAttrs, span: Span, mode: EnumMode) -> syn::Result<()> {
    if attrs.key.is_some() && attrs.index.is_some() {
        return Err(syn::Error::new(span, "`key` and `index` are mutually exclusive"));
    }
    if attrs.key.is_some() && mode != EnumMode::IntMap {
        return Err(syn::Error::new(
            span,
            "`key` on variants is only supported by integer-keyed map enums",
        ));
    }
    if attrs.index.is_some() && !matches!(mode, EnumMode::Array | EnumMode::IndexOnly | EnumMode::Tagged) {
        return Err(syn::Error::new(
            span,
            "`index` on variants is only supported by array, index_only and tagged enums",
        ));
    }
    if attrs.rename.is_some() && mode != EnumMode::ExternalMap {
        return Err(syn::Error::new(
            span,
            "`rename` on variants is only supported by externally tagged map enums",
        ));
    }
    let unsupported = [
        ("skip", attrs.skip),
        ("default", attrs.default.is_some()),
        ("skip_if_none", attrs.skip_if_none),
        ("skip_if", attrs.skip_if.is_some()),
        ("borrow", attrs.borrow),
        ("bytes", attrs.bytes),
        ("with", attrs.with.is_some()),
        ("encode_with", attrs.encode_with.is_some()),
        ("decode_with", attrs.decode_with.is_some()),
    ];
    for (name, present) in unsupported {
        if present {
            return Err(syn::Error::new(span, format!("`{name}` is not supported on enum variants")));
        }
    }
    Ok(())
}

fn validate_enum_field_attributes(
    attrs: &FieldAttrs,
    span: Span,
    mode: EnumMode,
    named: bool,
    single: bool,
    variant_has_key: bool,
) -> syn::Result<()> {
    let reject = |message: &str| Err(syn::Error::new(span, message.to_string()));
    match mode {
        EnumMode::ExternalMap | EnumMode::IntMap => {
            if named {
                if attrs.index.is_some() {
                    return reject("`index` on named map fields");
                }
                if variant_has_key && attrs.rename.is_some() {
                    return reject("`rename` on an integer-keyed field");
                }
            } else if single {
                if attrs.key.is_some() {
                    return reject("`key` on a newtype variant field; use named fields or an embedded struct");
                }
                if attrs.index.is_some() {
                    return reject("`index` on a map variant field");
                }
                if attrs.rename.is_some() {
                    return reject("`rename` on a newtype variant field");
                }
                if attrs.skip {
                    return reject("`skip` on a newtype variant field");
                }
                if attrs.skip_if_none || attrs.skip_if.is_some() {
                    return reject("conditional omission on a newtype variant field");
                }
            } else {
                if attrs.key.is_some() {
                    return reject("`key` on a tuple variant field");
                }
                if attrs.index.is_some() {
                    return reject("`index` on a map variant field");
                }
                if attrs.rename.is_some() {
                    return reject("`rename` on a tuple variant field");
                }
                if attrs.skip_if_none || attrs.skip_if.is_some() {
                    return reject("conditional omission on a tuple variant payload");
                }
            }
        }
        EnumMode::Tagged => {
            if attrs.index.is_some() {
                return reject("`index` on a tagged field; use `key`");
            }
            if attrs.rename.is_some() {
                return reject("`rename` on a tagged field; use `key`");
            }
        }
        EnumMode::Array => {
            if attrs.key.is_some() {
                return reject("`key` on an array enum field");
            }
            if attrs.index.is_some() {
                return reject("`index` on an array enum field");
            }
            if attrs.rename.is_some() {
                return reject("`rename` on an array enum field");
            }
            if attrs.skip_if_none || attrs.skip_if.is_some() {
                return reject("conditional omission on a fixed-position array enum field");
            }
        }
        EnumMode::IndexOnly => {}
    }
    Ok(())
}

/// Integer-keyed map keys for one enum variant's fields.
///
/// Fields default to their positional index; `#[cbor(key = N)]` overrides it.
fn variant_field_keys(fields: &Fields) -> syn::Result<Vec<WireKey>> {
    let mut keys = Vec::new();
    for (position, field) in fields.iter().enumerate() {
        let attrs = parse_field(&field.attrs)?;
        if attrs.skip {
            keys.push(WireKey::Skip(position));
        } else {
            keys.push(WireKey::Int(attrs.key.unwrap_or(position as i64)));
        }
    }
    let spans: Vec<Span> = fields.iter().map(syn::spanned::Spanned::span).collect();
    check_duplicate_keys(&keys, &spans)?;
    Ok(keys)
}

/// `#[cbor(tagged)]`: `[variant_index, {field_key: value, ...}]`.
///
/// This is the legacy map-enum encoding: a
/// two-element array holding the variant index and the variant's fields as an
/// integer-keyed map. `None` fields are omitted with `#[cbor(skip_if_none)]`.
fn expand_enum_tagged(
    input: &DeriveInput,
    container: &ContainerAttrs,
    variants: &[VariantInfo],
    direction: Direction,
    krate: &Path,
    tag_write: &Option<TokenStream2>,
    tag_read: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    match direction {
        Direction::Encode => {
            let (impl_generics, ty_generics, where_clause) = encode_generics(input, container, krate);
            let mut arms = Vec::new();
            for variant in variants {
                let ident = &variant.ident;
                let index = variant.index;
                let bindings = (0..variant.fields.len())
                    .map(|i| format_ident!("__f{i}"))
                    .collect::<Vec<_>>();
                let pattern = variant_pattern(ident, &variant.fields, &bindings);
                if matches!(variant.fields, Fields::Unit) {
                    arms.push(quote! {
                        #pattern => {
                            e.array(2)?;
                            e.u64(#index)?;
                            e.map(0)?;
                        }
                    });
                    continue;
                }

                let fields = field_infos(&variant.fields)?;
                let keys = variant_field_keys(&variant.fields)?;
                let map = encode_map_fields(container, &fields, &keys, krate, direction, |field| {
                    let binding = &bindings[field.position];
                    quote!(#binding)
                })?;

                arms.push(quote! {
                    #pattern => {
                        e.array(2)?;
                        e.u64(#index)?;
                        #map
                    }
                });
            }
            Ok(quote! {
                impl #impl_generics #krate::Encode for #name #ty_generics #where_clause {
                    fn encode<W: #krate::Write>(&self, e: &mut #krate::Encoder<W>)
                        -> ::core::result::Result<(), W::Error>
                    {
                        #tag_write
                        match self { #(#arms)* }
                        Ok(())
                    }
                }
            })
        }
        Direction::Decode => {
            let (impl_generics, ty_generics, where_clause) = decode_generics(input, container, krate)?;
            let lifetime = decode_lifetime(input);
            let mut arms = Vec::new();
            for variant in variants {
                let ident = &variant.ident;
                let index = variant.index;
                if matches!(variant.fields, Fields::Unit) {
                    arms.push(quote! {
                        #index => {
                            d.skip()?;
                            Ok(Self::#ident)
                        }
                    });
                    continue;
                }

                let fields = field_infos(&variant.fields)?;
                let keys = variant_field_keys(&variant.fields)?;
                let construct = variant_construct(ident, &variant.fields, krate)?;
                let body = decode_map_fields(container, &fields, &keys, krate, construct, |_, position| {
                    format_ident!("__f{position}")
                })?;
                arms.push(quote! {
                    #index => {
                        #body
                    }
                });
            }
            Ok(quote! {
                impl #impl_generics #krate::Decode<#lifetime> for #name #ty_generics #where_clause {
                    fn decode(d: &mut #krate::Decoder<#lifetime>) -> #krate::Result<Self> {
                        #tag_read
                        d.enter_depth()?;
                        let result = (|| {
                            let __start = d.position();
                            if ::core::option::Option::Some(2) != d.array()? {
                                return Err(#krate::Error::message("expected enum (2-element array)").at(__start));
                            }
                            let __index = d.u64()?;
                            match __index {
                                #(#arms)*
                                _ => Err(#krate::Error::new(#krate::ErrorKind::UnknownVariant, d.position())),
                            }
                        })();
                        d.leave_depth();
                        result
                    }
                }
            })
        }
    }
}

fn expand_enum_index_only(
    input: &DeriveInput,
    container: &ContainerAttrs,
    variants: &[VariantInfo],
    direction: Direction,
    krate: &Path,
    tag_write: &Option<TokenStream2>,
    tag_read: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    match direction {
        Direction::Encode => {
            let (impl_generics, ty_generics, where_clause) = encode_generics(input, container, krate);
            let arms = variants.iter().map(|v| {
                let ident = &v.ident;
                let index = v.index;
                quote!(Self::#ident => e.u64(#index)?,)
            });
            Ok(quote! {
                impl #impl_generics #krate::Encode for #name #ty_generics #where_clause {
                    fn encode<W: #krate::Write>(&self, e: &mut #krate::Encoder<W>)
                        -> ::core::result::Result<(), W::Error>
                    {
                        #tag_write
                        match self { #(#arms)* }
                        Ok(())
                    }
                }
            })
        }
        Direction::Decode => {
            let (impl_generics, ty_generics, where_clause) = decode_generics(input, container, krate)?;
            let lifetime = decode_lifetime(input);
            let arms = variants.iter().map(|v| {
                let ident = &v.ident;
                let index = v.index;
                quote!(#index => Ok(Self::#ident),)
            });
            Ok(quote! {
                impl #impl_generics #krate::Decode<#lifetime> for #name #ty_generics #where_clause {
                    fn decode(d: &mut #krate::Decoder<#lifetime>) -> #krate::Result<Self> {
                        #tag_read
                        match d.u64()? {
                            #(#arms)*
                            _ => Err(#krate::Error::new(#krate::ErrorKind::UnknownVariant, d.position())),
                        }
                    }
                }
            })
        }
    }
}

fn expand_enum_array(
    input: &DeriveInput,
    container: &ContainerAttrs,
    variants: &[VariantInfo],
    direction: Direction,
    krate: &Path,
    tag_write: &Option<TokenStream2>,
    tag_read: &TokenStream2,
) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    match direction {
        Direction::Encode => {
            let (impl_generics, ty_generics, where_clause) = encode_generics(input, container, krate);
            let arms = variants
                .iter()
                .map(|variant| -> syn::Result<TokenStream2> {
                    let ident = &variant.ident;
                    let index = variant.index;
                    let len = 1 + variant.fields.len();
                    let bindings = (0..variant.fields.len())
                        .map(|i| format_ident!("__f{i}"))
                        .collect::<Vec<_>>();
                    let pattern = variant_pattern(ident, &variant.fields, &bindings);
                    let mut body = Vec::new();
                    for (i, field) in variant.fields.iter().enumerate() {
                        let attrs = parse_field(&field.attrs)?;
                        if attrs.skip {
                            body.push(quote!(e.null()?;));
                        } else {
                            let binding = &bindings[i];
                            body.push(encode_field_expr(krate, &field.ty, &attrs, &quote!(#binding), direction)?);
                        }
                    }
                    Ok(quote! {
                        #pattern => {
                            e.array(#len)?;
                            e.u64(#index)?;
                            #(#body)*
                        }
                    })
                })
                .collect::<syn::Result<Vec<_>>>()?;
            Ok(quote! {
                impl #impl_generics #krate::Encode for #name #ty_generics #where_clause {
                    fn encode<W: #krate::Write>(&self, e: &mut #krate::Encoder<W>)
                        -> ::core::result::Result<(), W::Error>
                    {
                        #tag_write
                        match self { #(#arms)* }
                        Ok(())
                    }
                }
            })
        }
        Direction::Decode => {
            let (impl_generics, ty_generics, where_clause) = decode_generics(input, container, krate)?;
            let lifetime = decode_lifetime(input);
            let arms = variants
                .iter()
                .map(|variant| -> syn::Result<TokenStream2> {
                    let ident = &variant.ident;
                    let index = variant.index;
                    let fields = &variant.fields;
                    let mut declarations = Vec::new();
                    let mut decode_arms = Vec::new();
                    for (i, field) in fields.iter().enumerate() {
                        let binding = format_ident!("__f{i}");
                        let ty = &field.ty;
                        let attrs = parse_field(&field.attrs)?;
                        declarations.push(
                            quote!(let mut #binding: ::core::option::Option<#ty> = ::core::option::Option::None;),
                        );
                        let decode = if attrs.skip {
                            quote!(d.skip()?;)
                        } else {
                            let decode_expr = decode_field_expr(krate, &field.ty, &attrs, Direction::Decode)?;
                            quote!(#binding = ::core::option::Option::Some(#decode_expr);)
                        };
                        decode_arms.push(quote!(#i => { #decode }));
                    }
                    let construct = variant_construct(ident, fields, krate)?;
                    Ok(quote! {
                        #index => {
                            #(#declarations)*
                            let mut __i = 0usize;
                            if let ::core::option::Option::Some(__len) = __fields_len {
                                for _ in 0..__len {
                                    match __i {
                                        #(#decode_arms)*
                                        _ => { d.skip()?; }
                                    }
                                    __i += 1;
                                }
                            } else {
                                loop {
                                    if d.is_break() { d.read_break()?; break; }
                                    match __i {
                                        #(#decode_arms)*
                                        _ => { d.skip()?; }
                                    }
                                    __i += 1;
                                }
                            }
                            #construct
                        }
                    })
                })
                .collect::<syn::Result<Vec<_>>>()?;
            Ok(quote! {
                impl #impl_generics #krate::Decode<#lifetime> for #name #ty_generics #where_clause {
                    fn decode(d: &mut #krate::Decoder<#lifetime>) -> #krate::Result<Self> {
                        #tag_read
                        d.enter_depth()?;
                        let result = (|| {
                            let __start = d.position();
                            let __array = d.array()?;
                            if __array == ::core::option::Option::Some(0) {
                                return Err(#krate::Error::message("enum array is missing the variant index").at(__start));
                            }
                            let __index = d.u64()?;
                            let __fields_len = __array.map(|n| n.saturating_sub(1));
                            match __index {
                                #(#arms)*
                                _ => Err(#krate::Error::new(#krate::ErrorKind::UnknownVariant, d.position())),
                            }
                        })();
                        d.leave_depth();
                        result
                    }
                }
            })
        }
    }
}

fn expand_enum_map(
    input: &DeriveInput,
    container: &ContainerAttrs,
    variants: &[VariantInfo],
    direction: Direction,
    krate: &Path,
    tag_write: &Option<TokenStream2>,
    tag_read: &TokenStream2,
    has_key: bool,
) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let keys = variant_keys(container, variants, has_key)?;
    let external = !has_key;
    match direction {
        Direction::Encode => {
            let (impl_generics, ty_generics, where_clause) = encode_generics(input, container, krate);
            let order = key_order(&keys, container.declaration_order);
            let mut arms = Vec::new();
            for &index in &order {
                let variant = &variants[index];
                let key = &keys[index];
                let ident = &variant.ident;
                let bindings = (0..variant.fields.len())
                    .map(|i| format_ident!("__f{i}"))
                    .collect::<Vec<_>>();
                let pattern = variant_pattern(ident, &variant.fields, &bindings);

                if external && matches!(variant.fields, Fields::Unit) {
                    let WireKey::Text(name) = key else {
                        return Err(syn::Error::new(variant.span, "unit variants need a text key"));
                    };
                    arms.push(quote! {
                        #pattern => { e.text(#name)?; }
                    });
                    continue;
                }

                let key_write = match key {
                    WireKey::Text(name) => quote!(e.text(#name)?;),
                    WireKey::Int(value) if *value >= 0 => {
                        let value = *value as u64;
                        quote!(e.u64(#value)?;)
                    }
                    WireKey::Int(value) => quote!(e.i64(#value)?;),
                    WireKey::Skip(_) => TokenStream2::new(),
                };
                let payload = match &variant.fields {
                    Fields::Unit => quote!(e.null()?;),
                    Fields::Unnamed(fields) if fields.unnamed.len() == 1 => {
                        let field = &fields.unnamed[0];
                        let attrs = parse_field(&field.attrs)?;
                        if attrs.skip {
                            quote!(e.null()?;)
                        } else {
                            encode_field_expr(krate, &field.ty, &attrs, &quote!(__f0), direction)?
                        }
                    }
                    Fields::Unnamed(fields) => {
                        let len = fields.unnamed.len();
                        let mut body = Vec::new();
                        for (i, field) in fields.unnamed.iter().enumerate() {
                            let attrs = parse_field(&field.attrs)?;
                            let binding = &bindings[i];
                            if attrs.skip {
                                body.push(quote!(e.null()?;));
                            } else {
                                body.push(encode_field_expr(krate, &field.ty, &attrs, &quote!(#binding), direction)?);
                            }
                        }
                        quote! {
                            e.array(#len)?;
                            #(#body)*
                        }
                    }
                    Fields::Named(_) => {
                        let fields = field_infos(&variant.fields)?;
                        let field_keys = map_keys(container, &fields)?;
                        encode_map_fields(container, &fields, &field_keys, krate, direction, |field| {
                            let binding = &bindings[field.position];
                            quote!(#binding)
                        })?
                    }
                };
                arms.push(quote! {
                    #pattern => {
                        e.map(1)?;
                        #key_write
                        #payload
                    }
                });
            }
            Ok(quote! {
                impl #impl_generics #krate::Encode for #name #ty_generics #where_clause {
                    fn encode<W: #krate::Write>(&self, e: &mut #krate::Encoder<W>)
                        -> ::core::result::Result<(), W::Error>
                    {
                        #tag_write
                        match self { #(#arms)* }
                        Ok(())
                    }
                }
            })
        }
        Direction::Decode => {
            let (impl_generics, ty_generics, where_clause) = decode_generics(input, container, krate)?;
            let lifetime = decode_lifetime(input);
            let mut unit_arms = Vec::new();
            let mut map_arms = Vec::new();
            let all_non_negative = keys.iter().all(|key| match key {
                WireKey::Int(value) => *value >= 0,
                _ => true,
            });
            for (variant, key) in variants.iter().zip(keys.iter()) {
                let ident = &variant.ident;
                if external && matches!(variant.fields, Fields::Unit) {
                    let WireKey::Text(name) = key else {
                        return Err(syn::Error::new(variant.span, "unit variants need a text key"));
                    };
                    unit_arms.push(quote!(#name => Ok(Self::#ident),));
                    continue;
                }
                let key_match = key_match(krate, key, !all_non_negative)?;
                let decode_payload = decode_variant_payload(variant, krate, container)?;
                map_arms.push(quote! {
                    #key_match => { #decode_payload }
                });
            }

            let map_check = quote! {
                let __pair = d.map()?;
                if let ::core::option::Option::Some(__len) = __pair {
                    if __len != 1 {
                        return Err(#krate::Error::message("expected a one-entry map").at(__start));
                    }
                } else if d.is_break() {
                    return Err(#krate::Error::message("expected a one-entry map").at(__start));
                }
            };
            let map_finish = quote! {
                if __pair.is_none() {
                    if !d.is_break() {
                        return Err(#krate::Error::message("expected one map entry").at(d.position()));
                    }
                    d.read_break()?;
                }
            };

            let dispatch = if external {
                quote! {
                    match d.datatype()? {
                        #krate::Type::Text => {
                            let __key = d.text()?;
                            match __key {
                                #(#unit_arms)*
                                _ => Err(#krate::Error::new(#krate::ErrorKind::UnknownVariant, d.position())),
                            }
                        }
                        #krate::Type::Map | #krate::Type::MapIndef => {
                            #map_check
                            let __key = d.text()?;
                            let __result = match __key {
                                #(#map_arms)*
                                _ => Err(#krate::Error::new(#krate::ErrorKind::UnknownVariant, d.position())),
                            };
                            #map_finish
                            __result
                        }
                        _ => Err(#krate::Error::message("expected enum text or map").at(__start)),
                    }
                }
            } else if all_non_negative {
                quote! {
                    #map_check
                    let __key = d.u64()?;
                    let __result = match __key {
                        #(#map_arms)*
                        _ => Err(#krate::Error::new(#krate::ErrorKind::UnknownVariant, d.position())),
                    };
                    #map_finish
                    __result
                }
            } else {
                quote! {
                    #map_check
                    let __key = d.i64()?;
                    let __result = match __key {
                        #(#map_arms)*
                        _ => Err(#krate::Error::new(#krate::ErrorKind::UnknownVariant, d.position())),
                    };
                    #map_finish
                    __result
                }
            };

            Ok(quote! {
                impl #impl_generics #krate::Decode<#lifetime> for #name #ty_generics #where_clause {
                    fn decode(d: &mut #krate::Decoder<#lifetime>) -> #krate::Result<Self> {
                        #tag_read
                        d.enter_depth()?;
                        let result = (|| {
                            let __start = d.position();
                            #dispatch
                        })();
                        d.leave_depth();
                        result
                    }
                }
            })
        }
    }
}

fn decode_variant_payload(
    variant: &VariantInfo,
    krate: &Path,
    container: &ContainerAttrs,
) -> syn::Result<TokenStream2> {
    let ident = &variant.ident;
    match &variant.fields {
        Fields::Unit => Ok(quote! {
            if d.peek_byte()? == 0xf6 { d.null()?; } else { d.skip()?; }
            Ok(Self::#ident)
        }),
        Fields::Unnamed(fields) if fields.unnamed.len() == 1 => {
            let field = fields.unnamed.first().unwrap();
            let attrs = parse_field(&field.attrs)?;
            let decode_expr = decode_field_expr(krate, &field.ty, &attrs, Direction::Decode)?;
            Ok(quote!(Ok(Self::#ident(#decode_expr))))
        }
        Fields::Unnamed(fields) => {
            let mut declarations = Vec::new();
            let mut decode_arms = Vec::new();
            for (i, field) in fields.unnamed.iter().enumerate() {
                let binding = format_ident!("__f{i}");
                let ty = &field.ty;
                let attrs = parse_field(&field.attrs)?;
                declarations
                    .push(quote!(let mut #binding: ::core::option::Option<#ty> = ::core::option::Option::None;));
                let decode = if attrs.skip {
                    quote!(d.skip()?;)
                } else {
                    let decode_expr = decode_field_expr(krate, &field.ty, &attrs, Direction::Decode)?;
                    quote!(#binding = ::core::option::Option::Some(#decode_expr);)
                };
                decode_arms.push(quote!(#i => { #decode }));
            }
            let construct = variant_construct(ident, &variant.fields, krate)?;
            Ok(quote! {
                #(#declarations)*
                let mut __i = 0usize;
                match d.array()? {
                    ::core::option::Option::Some(__len) => {
                        for _ in 0..__len {
                            match __i {
                                #(#decode_arms)*
                                _ => { d.skip()?; }
                            }
                            __i += 1;
                        }
                    }
                    ::core::option::Option::None => loop {
                        if d.is_break() { d.read_break()?; break; }
                        match __i {
                            #(#decode_arms)*
                            _ => { d.skip()?; }
                        }
                        __i += 1;
                    }
                }
                #construct
            })
        }
        Fields::Named(_) => {
            let fields = field_infos(&variant.fields)?;
            let keys = map_keys(container, &fields)?;
            let construct = variant_construct(ident, &variant.fields, krate)?;
            decode_map_fields(container, &fields, &keys, krate, construct, |_, position| {
                format_ident!("__f{position}")
            })
        }
    }
}

fn struct_fields(data: &DataStruct) -> syn::Result<Vec<FieldInfo>> {
    field_infos(&data.fields)
}

fn field_infos(fields: &Fields) -> syn::Result<Vec<FieldInfo>> {
    let mut out = Vec::new();
    for (position, field) in fields.iter().enumerate() {
        let attrs = parse_field(&field.attrs)?;
        validate_field(&attrs, field)?;
        out.push(FieldInfo {
            ident: field.ident.clone(),
            ty: field.ty.clone(),
            attrs,
            position,
            span: field.span(),
        });
    }
    Ok(out)
}

fn validate_field(attrs: &FieldAttrs, field: &Field) -> syn::Result<()> {
    if attrs.key.is_some() && attrs.index.is_some() {
        return Err(syn::Error::new(field.span(), "`key` and `index` are mutually exclusive"));
    }
    if attrs.key.is_some() && attrs.rename.is_some() {
        return Err(syn::Error::new(field.span(), "`key` and `rename` are mutually exclusive"));
    }
    if attrs.bytes && attrs.with.is_some() {
        return Err(syn::Error::new(field.span(), "`bytes` and `with` are mutually exclusive"));
    }
    if attrs.skip && (attrs.default.is_some() || attrs.skip_if_none || attrs.skip_if.is_some()) {
        return Err(syn::Error::new(
            field.span(),
            "`skip` cannot be combined with `default`, `skip_if_none` or `skip_if`",
        ));
    }
    if attrs.skip
        && (attrs.key.is_some()
            || attrs.index.is_some()
            || attrs.rename.is_some()
            || attrs.borrow
            || attrs.bytes
            || attrs.with.is_some()
            || attrs.encode_with.is_some()
            || attrs.decode_with.is_some())
    {
        return Err(syn::Error::new(
            field.span(),
            "`skip` cannot be combined with encoding or decoding attributes",
        ));
    }
    Ok(())
}

/// Reject a bare borrowed byte slice.
///
/// A CBOR array of `u8` values is not contiguous, so `&[u8]` cannot implement
/// `Decode` for arrays. Requiring `#[cbor(bytes)]` prevents an encode/decode
/// asymmetry where the field encodes as an array but has no matching decoder.
fn validate_borrowed_byte_slices(input: &DeriveInput, direction: Direction) -> syn::Result<()> {
    fn check(field: &Field, direction: Direction) -> syn::Result<()> {
        let attrs = parse_field(&field.attrs)?;
        if attrs.bytes || attrs.skip {
            return Ok(());
        }
        let handles_decode = attrs.decode_with.is_some() || attrs.with.is_some();
        let handles_encode = attrs.encode_with.is_some() || attrs.with.is_some();
        let handled = match direction {
            Direction::Encode => handles_encode,
            Direction::Decode => handles_decode,
        };
        if handled {
            return Ok(());
        }
        if is_borrowed_byte_slice(&field.ty) {
            return Err(syn::Error::new(
                field.span(),
                "borrowed byte slices must use `#[cbor(bytes)]`; a CBOR array of u8 cannot be decoded into `&[u8]`",
            ));
        }
        Ok(())
    }

    match &input.data {
        Data::Struct(data) => {
            for field in &data.fields {
                check(field, direction)?;
            }
        }
        Data::Enum(data) => {
            for variant in &data.variants {
                for field in &variant.fields {
                    check(field, direction)?;
                }
            }
        }
        Data::Union(_) => {}
    }
    Ok(())
}

fn is_borrowed_byte_slice(ty: &Type) -> bool {
    let Type::Reference(reference) = ty else {
        return false;
    };
    let Type::Slice(slice) = &*reference.elem else {
        return false;
    };
    let Type::Path(path) = &*slice.elem else {
        return false;
    };
    path.path
        .segments
        .last()
        .map(|segment| segment.ident == "u8" && segment.arguments.is_empty())
        .unwrap_or(false)
}

struct FieldInfo {
    ident: Option<Ident>,
    ty: Type,
    attrs: FieldAttrs,
    position: usize,
    span: Span,
}

fn field_ident(field: &FieldInfo, index: usize) -> Ident {
    match &field.ident {
        Some(ident) => format_ident!("__field_{}", ident),
        None => format_ident!("__field_{index}"),
    }
}

fn field_access(field: &FieldInfo) -> TokenStream2 {
    match &field.ident {
        Some(ident) => quote!(self.#ident),
        None => {
            let index = syn::Index::from(field.position);
            quote!(self.#index)
        }
    }
}

fn struct_construct(fields: &[FieldInfo], _container: &ContainerAttrs, krate: &Path) -> syn::Result<TokenStream2> {
    let mut values = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        let binding = field_ident(field, index);
        let name = field
            .attrs
            .rename
            .clone()
            .or_else(|| field.ident.as_ref().map(unraw))
            .unwrap_or_else(|| index.to_string());
        let value = if field.attrs.skip {
            quote!(::core::default::Default::default())
        } else if let Some(default) = &field.attrs.default {
            match default {
                Some(path) => quote!(#binding.unwrap_or_else(|| #path())),
                None => quote!(#binding.unwrap_or_default()),
            }
        } else if field.attrs.skip_if_none {
            quote!(#binding.unwrap_or(::core::option::Option::None))
        } else if field.attrs.skip_if.is_some() {
            quote!(#binding.unwrap_or_default())
        } else if is_option(&field.ty) {
            quote!(#binding.unwrap_or(::core::option::Option::None))
        } else {
            let missing = quote!(#krate::Error::missing_field(#name));
            quote!(match #binding {
                ::core::option::Option::Some(value) => value,
                ::core::option::Option::None => return Err(#missing.at(__start)),
            })
        };
        if let Some(ident) = &field.ident {
            values.push(quote!(#ident: #value));
        } else {
            values.push(value);
        }
    }
    if fields.iter().any(|f| f.ident.is_none()) {
        Ok(quote!(Self(#(#values),*)))
    } else {
        Ok(quote!(Self { #(#values),* }))
    }
}

fn is_option(ty: &Type) -> bool {
    if let Type::Path(path) = ty {
        path.path.segments.last().map(|s| s.ident == "Option").unwrap_or(false)
    } else {
        false
    }
}

/// The `T` in `Option<T>`, when `ty` is an `Option`.
fn option_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else {
        return None;
    };
    let segment = path.path.segments.last()?;
    if segment.ident != "Option" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    args.args.iter().find_map(|arg| match arg {
        syn::GenericArgument::Type(ty) => Some(ty),
        _ => None,
    })
}

/// Build the encoding expression for one field.
///
/// `value` must be an expression of type `&T` (a borrow of the field).
fn encode_field_expr(
    krate: &Path,
    ty: &Type,
    attrs: &FieldAttrs,
    value: &TokenStream2,
    direction: Direction,
) -> syn::Result<TokenStream2> {
    let _ = direction;
    if attrs.bytes {
        if is_option(ty) {
            return Ok(quote! {
                match #value {
                    ::core::option::Option::Some(__bytes) => {
                        e.bytes(::core::convert::AsRef::<[u8]>::as_ref(__bytes))?;
                    }
                    ::core::option::Option::None => {
                        e.null()?;
                    }
                }
            });
        }
        return Ok(quote! {
            e.bytes(::core::convert::AsRef::<[u8]>::as_ref(#value))?;
        });
    }
    if let Some(path) = &attrs.encode_with {
        return Ok(quote!(#path(#value, e)?;));
    }
    if let Some(path) = &attrs.with {
        return Ok(quote!(#path::encode(#value, e)?;));
    }
    Ok(quote! {
        #krate::Encode::encode(#value, e)?;
    })
}

fn decode_field_expr(krate: &Path, ty: &Type, attrs: &FieldAttrs, _direction: Direction) -> syn::Result<TokenStream2> {
    if attrs.bytes {
        return Ok(quote!(#krate::DecodeBytes::decode_bytes(d)?));
    }
    if let Some(path) = &attrs.decode_with {
        return Ok(quote!(#path(d)?));
    }
    if let Some(path) = &attrs.with {
        return Ok(quote!(#path::decode(d)?));
    }
    Ok(quote!(<#ty as #krate::Decode>::decode(d)?))
}

#[derive(Clone)]
enum WireKey {
    Text(String),
    Int(i64),
    Skip(usize),
}

fn map_keys(container: &ContainerAttrs, fields: &[FieldInfo]) -> syn::Result<Vec<WireKey>> {
    let has_key = fields.iter().any(|f| f.attrs.key.is_some());
    let mut keys = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        if field.attrs.skip {
            keys.push(WireKey::Skip(index));
            continue;
        }
        if has_key {
            let key = field
                .attrs
                .key
                .ok_or_else(|| syn::Error::new(field.span, "all fields need `key = N` in an integer-keyed map"))?;
            keys.push(WireKey::Int(key));
        } else {
            let name = field
                .attrs
                .rename
                .clone()
                .or_else(|| field.ident.as_ref().map(unraw))
                .ok_or_else(|| syn::Error::new(field.span, "a tuple field needs `key = N` or `rename = \"...\"`"))?;
            let name = if field.attrs.rename.is_some() {
                name
            } else {
                container.rename_all.map(|r| r.apply(&name)).unwrap_or(name)
            };
            keys.push(WireKey::Text(name));
        }
    }
    check_duplicate_keys(&keys, &fields.iter().map(|f| f.span).collect::<Vec<_>>())?;
    Ok(keys)
}

fn key_order(keys: &[WireKey], declaration_order: bool) -> Vec<usize> {
    let mut order: Vec<usize> = (0..keys.len()).collect();
    if !declaration_order {
        let encoded: Vec<Vec<u8>> = keys.iter().map(encoded_key).collect();
        order.sort_by(|&a, &b| encoded[a].cmp(&encoded[b]));
    }
    order
}

fn variant_keys(container: &ContainerAttrs, variants: &[VariantInfo], has_key: bool) -> syn::Result<Vec<WireKey>> {
    let mut keys = Vec::new();
    for variant in variants {
        if has_key {
            let key = variant
                .attrs
                .key
                .ok_or_else(|| syn::Error::new(variant.span, "all variants need `key = N` in an integer-keyed enum"))?;
            keys.push(WireKey::Int(key));
        } else {
            let name = variant.attrs.rename.clone().unwrap_or_else(|| unraw(&variant.ident));
            let name = if variant.attrs.rename.is_some() {
                name
            } else {
                container.rename_all.map(|r| r.apply(&name)).unwrap_or(name)
            };
            keys.push(WireKey::Text(name));
        }
    }
    check_duplicate_keys(&keys, &variants.iter().map(|v| v.span).collect::<Vec<_>>())?;
    Ok(keys)
}

fn check_duplicate_keys(keys: &[WireKey], spans: &[Span]) -> syn::Result<()> {
    let encoded: Vec<Option<Vec<u8>>> = keys
        .iter()
        .map(|key| match key {
            WireKey::Skip(_) => None,
            _ => Some(encoded_key(key)),
        })
        .collect();
    for i in 0..encoded.len() {
        let Some(a) = &encoded[i] else { continue };
        for j in (i + 1)..encoded.len() {
            let Some(b) = &encoded[j] else { continue };
            if a == b {
                return Err(syn::Error::new(spans[j], "duplicate CBOR map key"));
            }
        }
    }
    Ok(())
}

fn encoded_key(key: &WireKey) -> Vec<u8> {
    match key {
        WireKey::Text(name) => {
            let mut out = encode_head(0x60, name.len() as u64);
            out.extend_from_slice(name.as_bytes());
            out
        }
        WireKey::Int(value) => {
            if *value >= 0 {
                encode_head(0x00, *value as u64)
            } else {
                encode_head(0x20, (-1 - *value) as u64)
            }
        }
        WireKey::Skip(index) => vec![0xff, *index as u8, 0xff],
    }
}

fn encode_head(major: u8, value: u64) -> Vec<u8> {
    if value < 24 {
        vec![major | value as u8]
    } else if value <= u8::MAX as u64 {
        vec![major | 24, value as u8]
    } else if value <= u16::MAX as u64 {
        let mut out = vec![major | 25];
        out.extend_from_slice(&(value as u16).to_be_bytes());
        out
    } else if value <= u32::MAX as u64 {
        let mut out = vec![major | 26];
        out.extend_from_slice(&(value as u32).to_be_bytes());
        out
    } else {
        let mut out = vec![major | 27];
        out.extend_from_slice(&value.to_be_bytes());
        out
    }
}

fn keys_write(krate: &Path, key: &WireKey) -> syn::Result<TokenStream2> {
    let _ = krate;
    Ok(match key {
        WireKey::Text(name) => quote!(e.text(#name)?;),
        WireKey::Int(value) if *value >= 0 => {
            let value = *value as u64;
            quote!(e.u64(#value)?;)
        }
        WireKey::Int(value) => quote!(e.i64(#value)?;),
        WireKey::Skip(_) => TokenStream2::new(),
    })
}

fn key_match(krate: &Path, key: &WireKey, signed: bool) -> syn::Result<TokenStream2> {
    let _ = krate;
    Ok(match key {
        WireKey::Text(name) => quote!(#name),
        WireKey::Int(value) if signed => quote!(#value),
        WireKey::Int(value) if *value >= 0 => {
            let value = *value as u64;
            quote!(#value)
        }
        WireKey::Int(value) => quote!(#value),
        WireKey::Skip(_) => quote!(_),
    })
}

fn array_indices(fields: &[FieldInfo]) -> syn::Result<Vec<usize>> {
    let mut indices = Vec::new();
    for field in fields {
        let index = field.attrs.index.unwrap_or(field.position);
        if indices.contains(&index) {
            return Err(syn::Error::new(field.span, "duplicate array index"));
        }
        indices.push(index);
    }
    Ok(indices)
}

struct VariantInfo {
    ident: Ident,
    index: u64,
    attrs: FieldAttrs,
    fields: Fields,
    span: Span,
}

fn enum_variants(data: &DataEnum) -> syn::Result<Vec<VariantInfo>> {
    let mut out = Vec::new();
    for (position, variant) in data.variants.iter().enumerate() {
        let attrs = parse_field(&variant.attrs)?;
        let index = attrs.index.map(|i| i as u64).unwrap_or(position as u64);
        if out.iter().any(|v: &VariantInfo| v.index == index) {
            return Err(syn::Error::new(variant.span(), "duplicate variant index"));
        }
        out.push(VariantInfo {
            ident: variant.ident.clone(),
            index,
            attrs,
            fields: variant.fields.clone(),
            span: variant.span(),
        });
    }
    Ok(out)
}

fn variant_pattern(ident: &Ident, fields: &Fields, bindings: &[Ident]) -> TokenStream2 {
    match fields {
        Fields::Unit => quote!(Self::#ident),
        Fields::Unnamed(_) => quote!(Self::#ident(#(#bindings),*)),
        Fields::Named(fields) => {
            let names = fields.named.iter().map(|f| f.ident.as_ref().unwrap());
            let bindings = bindings.iter();
            quote!(Self::#ident { #(#names: #bindings),* })
        }
    }
}

fn variant_construct(ident: &Ident, fields: &Fields, krate: &Path) -> syn::Result<TokenStream2> {
    let mut values = Vec::new();
    for (i, field) in fields.iter().enumerate() {
        let binding = format_ident!("__f{i}");
        let attrs = parse_field(&field.attrs)?;
        let value = if attrs.skip {
            quote!(::core::default::Default::default())
        } else if let Some(default) = &attrs.default {
            match default {
                Some(path) => quote!(#binding.unwrap_or_else(|| #path())),
                None => quote!(#binding.unwrap_or_default()),
            }
        } else if attrs.skip_if_none || attrs.skip_if.is_some() {
            quote!(#binding.unwrap_or_default())
        } else if is_option(&field.ty) {
            quote!(#binding.unwrap_or(::core::option::Option::None))
        } else {
            quote!(match #binding {
                ::core::option::Option::Some(value) => value,
                ::core::option::Option::None => return Err(#krate::Error::missing_field("variant field").at(__start)),
            })
        };
        values.push(value);
    }
    Ok(match fields {
        Fields::Unit => quote!(Ok(Self::#ident)),
        Fields::Unnamed(_) => quote!(Ok(Self::#ident(#(#values),*))),
        Fields::Named(fields) => {
            let names = fields.named.iter().map(|f| f.ident.as_ref().unwrap());
            let values = values.iter();
            quote!(Ok(Self::#ident { #(#names: #values),* }))
        }
    })
}

fn krate(container: &ContainerAttrs) -> Path {
    container.krate.clone().unwrap_or_else(|| syn::parse_quote!(::cbor))
}

fn decode_lifetime(input: &DeriveInput) -> syn::Lifetime {
    let mut name = String::from("__cbor");
    loop {
        let candidate = syn::Lifetime::new(&format!("'{name}"), Span::call_site());
        if !input.generics.lifetimes().any(|l| l.lifetime.ident == name) {
            return candidate;
        }
        name.push('_');
    }
}

fn encode_generics(
    input: &DeriveInput,
    container: &ContainerAttrs,
    krate: &Path,
) -> (TokenStream2, TokenStream2, TokenStream2) {
    let mut generics = input.generics.clone();
    if let Some(bound) = &container.bound {
        let predicates = parse_bounds(bound);
        generics.make_where_clause().predicates.extend(predicates);
    } else {
        let idents: Vec<Ident> = generics.type_params().map(|p| p.ident.clone()).collect();
        for ident in idents {
            generics
                .make_where_clause()
                .predicates
                .push(syn::parse_quote!(#ident: #krate::Encode));
        }
    }
    let (impl_generics, _, where_clause) = generics.split_for_impl();
    let (_, ty_generics, _) = input.generics.split_for_impl();
    (
        quote!(#impl_generics),
        quote!(#ty_generics),
        where_clause.map(|w| quote!(#w)).unwrap_or_default(),
    )
}

fn decode_generics(
    input: &DeriveInput,
    container: &ContainerAttrs,
    krate: &Path,
) -> syn::Result<(TokenStream2, TokenStream2, TokenStream2)> {
    let lifetime = decode_lifetime(input);
    let mut generics = input.generics.clone();
    generics
        .params
        .insert(0, GenericParam::Lifetime(syn::LifetimeParam::new(lifetime.clone())));
    let borrows = fields_borrow(input);
    if let Some(bound) = &container.bound {
        let predicates = parse_bounds(bound);
        generics.make_where_clause().predicates.extend(predicates);
    } else {
        for param in input.generics.type_params() {
            let ident = &param.ident;
            generics
                .make_where_clause()
                .predicates
                .push(syn::parse_quote!(#ident: #krate::Decode<#lifetime>));
        }
        if borrows {
            for param in input.generics.lifetimes() {
                let lt = &param.lifetime;
                generics
                    .make_where_clause()
                    .predicates
                    .push(syn::parse_quote!(#lifetime: #lt));
            }
        }
    }
    let (impl_generics, _, where_clause) = generics.split_for_impl();
    let (_, ty_generics, _) = input.generics.split_for_impl();
    Ok((
        quote!(#impl_generics),
        quote!(#ty_generics),
        where_clause.map(|w| quote!(#w)).unwrap_or_default(),
    ))
}

fn parse_bounds(bound: &str) -> Punctuated<WherePredicate, Token![,]> {
    if bound.trim().is_empty() {
        return Punctuated::new();
    }
    syn::parse_str::<WherePredicateList>(bound)
        .map(|list| list.0)
        .unwrap_or_else(|_| Punctuated::new())
}

struct WherePredicateList(Punctuated<WherePredicate, Token![,]>);

impl Parse for WherePredicateList {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        Ok(WherePredicateList(Punctuated::parse_terminated(input)?))
    }
}

fn fields_borrow(input: &DeriveInput) -> bool {
    struct Visitor {
        found: bool,
    }
    impl<'ast> Visit<'ast> for Visitor {
        fn visit_type_reference(&mut self, _: &'ast syn::TypeReference) {
            self.found = true;
        }
    }
    let mut visitor = Visitor {
        found: false,
    };
    match &input.data {
        Data::Struct(data) => {
            for field in &data.fields {
                if parse_field(&field.attrs).map(|a| a.borrow).unwrap_or(false) {
                    return true;
                }
                visitor.visit_type(&field.ty);
            }
        }
        Data::Enum(data) => {
            for variant in &data.variants {
                for field in &variant.fields {
                    if parse_field(&field.attrs).map(|a| a.borrow).unwrap_or(false) {
                        return true;
                    }
                    visitor.visit_type(&field.ty);
                }
            }
        }
        Data::Union(_) => {}
    }
    visitor.found
}

fn tag_check(container: &ContainerAttrs, _krate: &Path) -> TokenStream2 {
    match container.tag {
        Some(tag) if container.tag_optional => quote! {
            if d.peek_byte()? & 0xe0 == 0xc0 {
                d.tag_expected(#tag)?;
            }
        },
        Some(tag) => quote!(d.tag_expected(#tag)?;),
        None => TokenStream2::new(),
    }
}

fn unraw(ident: &Ident) -> String {
    ident.to_string().trim_start_matches("r#").to_string()
}

#[cfg(test)]
mod tests {
    use quote::ToTokens;

    use super::*;

    #[test]
    fn borrowed_byte_slices_require_the_bytes_attribute() {
        let input: DeriveInput = syn::parse_quote! {
            struct S<'a> {
                data: &'a [u8],
            }
        };
        let error = expand(input.to_token_stream(), Direction::Decode).unwrap_err();
        assert!(error.to_string().contains("#[cbor(bytes)]"));
    }

    #[test]
    fn annotated_borrowed_byte_slices_are_accepted() {
        let input: DeriveInput = syn::parse_quote! {
            struct S<'a> {
                #[cbor(bytes)]
                data: &'a [u8],
            }
        };
        assert!(expand(input.to_token_stream(), Direction::Decode).is_ok());
    }
}

#[cfg(test)]
mod enum_attribute_tests {
    use quote::quote;

    use super::*;

    fn assert_error(input: TokenStream2, needle: &str) {
        for direction in [Direction::Encode, Direction::Decode] {
            let error = expand(input.clone(), direction).unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains(needle),
                "direction {direction:?}: expected {needle:?}, got {message:?}"
            );
        }
    }

    fn assert_ok(input: TokenStream2) {
        for direction in [Direction::Encode, Direction::Decode] {
            if let Err(error) = expand(input.clone(), direction) {
                panic!("direction {direction:?} failed: {error}");
            }
        }
    }

    #[test]
    fn named_variant_field_keys_are_accepted_in_both_map_modes() {
        assert_ok(quote! {
            enum E {
                V {
                    #[cbor(key = 0)]
                    a: u64,
                },
            }
        });
        assert_ok(quote! {
            enum E {
                #[cbor(key = 4)]
                V {
                    #[cbor(key = 0)]
                    a: u64,
                },
            }
        });
    }

    #[test]
    fn all_variants_need_a_key_in_an_integer_keyed_enum() {
        assert_error(
            quote! {
                enum E {
                    #[cbor(key = 0)]
                    A,
                    B,
                }
            },
            "all variants need `key = N`",
        );
    }

    #[test]
    fn named_variant_field_keys_must_be_complete() {
        assert_error(
            quote! {
                enum E {
                    V {
                        #[cbor(key = 0)]
                        a: u64,
                        b: u64,
                    },
                }
            },
            "all fields need `key = N`",
        );
    }

    #[test]
    fn key_and_rename_are_mutually_exclusive() {
        assert_error(
            quote! {
                enum E {
                    V {
                        #[cbor(key = 0)]
                        #[cbor(rename = "a")]
                        a: u64,
                    },
                }
            },
            "`key` and `rename` are mutually exclusive",
        );
    }

    #[test]
    fn key_and_index_are_mutually_exclusive() {
        assert_error(
            quote! {
                enum E {
                    V {
                        #[cbor(key = 0)]
                        #[cbor(index = 0)]
                        a: u64,
                    },
                }
            },
            "`key` and `index` are mutually exclusive",
        );
    }

    #[test]
    fn field_keys_are_rejected_on_array_and_tuple_payloads() {
        assert_error(
            quote! {
                #[cbor(array)]
                enum E {
                    V {
                        #[cbor(key = 0)]
                        a: u64,
                    },
                }
            },
            "`key` on an array enum field",
        );
        assert_error(
            quote! {
                enum E {
                    V(#[cbor(key = 0)] u64),
                }
            },
            "`key` on a newtype variant field",
        );
        assert_error(
            quote! {
                enum E {
                    V(#[cbor(key = 0)] u64, u64),
                }
            },
            "`key` on a tuple variant field",
        );
    }

    #[test]
    fn variant_key_is_rejected_outside_int_keyed_map_mode() {
        assert_error(
            quote! {
                #[cbor(array)]
                enum E {
                    #[cbor(key = 0)]
                    V,
                }
            },
            "`key` on variants is only supported by integer-keyed map enums",
        );
        assert_error(
            quote! {
                #[cbor(tagged)]
                enum E {
                    #[cbor(key = 0)]
                    V,
                }
            },
            "`key` on variants is only supported by integer-keyed map enums",
        );
    }

    #[test]
    fn variant_index_is_rejected_in_map_modes() {
        assert_error(
            quote! {
                enum E {
                    #[cbor(index = 2)]
                    V,
                }
            },
            "`index` on variants is only supported by array, index_only and tagged enums",
        );
    }

    #[test]
    fn variant_rename_is_only_allowed_with_external_tagging() {
        assert_error(
            quote! {
                #[cbor(tagged)]
                enum E {
                    #[cbor(rename = "V")]
                    V,
                }
            },
            "`rename` on variants is only supported by externally tagged map enums",
        );
        assert_error(
            quote! {
                enum E {
                    #[cbor(key = 0)]
                    #[cbor(rename = "V")]
                    V,
                }
            },
            "`rename` on variants is only supported by externally tagged map enums",
        );
    }

    #[test]
    fn rename_all_requires_an_emitted_text_key() {
        assert_error(
            quote! {
                #[cbor(tagged)]
                #[cbor(rename_all = "camelCase")]
                enum E {
                    V,
                }
            },
            "`rename_all` has no effect on this enum representation",
        );
        assert_error(
            quote! {
                #[cbor(rename_all = "camelCase")]
                enum E {
                    #[cbor(key = 0)]
                    V {
                        #[cbor(key = 0)]
                        a: u64,
                    },
                }
            },
            "`rename_all` has no effect on this enum representation",
        );
    }

    #[test]
    fn declaration_order_and_deny_unknown_fields_are_rejected_for_positional_arrays() {
        assert_error(
            quote! {
                #[cbor(array)]
                #[cbor(declaration_order)]
                enum E {
                    V,
                }
            },
            "`declaration_order` is only supported by map and tagged enums",
        );
        assert_error(
            quote! {
                #[cbor(array)]
                #[cbor(deny_unknown_fields)]
                enum E {
                    V,
                }
            },
            "`deny_unknown_fields` is only supported by map and tagged enums",
        );
    }

    #[test]
    fn conditional_omission_is_rejected_for_fixed_position_fields() {
        assert_error(
            quote! {
                #[cbor(array)]
                enum E {
                    V(#[cbor(skip_if_none)] Option<u64>),
                }
            },
            "conditional omission on a fixed-position array enum field",
        );
        assert_error(
            quote! {
                enum E {
                    V(#[cbor(skip_if = "is_zero")] u64, u64),
                }
            },
            "conditional omission on a tuple variant payload",
        );
        assert_error(
            quote! {
                enum E {
                    V(#[cbor(skip_if = "is_zero")] u64),
                }
            },
            "conditional omission on a newtype variant field",
        );
    }

    #[test]
    fn skip_cannot_be_combined_with_key_or_rename() {
        assert_error(
            quote! {
                enum E {
                    V {
                        #[cbor(skip)]
                        #[cbor(key = 0)]
                        a: u64,
                    },
                }
            },
            "`skip` cannot be combined with encoding or decoding attributes",
        );
        assert_error(
            quote! {
                enum E {
                    V {
                        #[cbor(skip)]
                        #[cbor(rename = "a")]
                        a: u64,
                    },
                }
            },
            "`skip` cannot be combined with encoding or decoding attributes",
        );
    }

    #[test]
    fn variant_only_attributes_are_rejected() {
        assert_error(
            quote! {
                enum E {
                    #[cbor(skip)]
                    V,
                }
            },
            "`skip` is not supported on enum variants",
        );
        assert_error(
            quote! {
                enum E {
                    #[cbor(default)]
                    V,
                }
            },
            "`default` is not supported on enum variants",
        );
    }

    #[test]
    fn struct_attributes_are_validated_against_the_representation() {
        assert_error(
            quote! {
                struct S {
                    #[cbor(index = 0)]
                    a: u64,
                }
            },
            "`index` is only supported on array struct fields",
        );
        assert_error(
            quote! {
                #[cbor(array)]
                struct S {
                    #[cbor(rename = "a")]
                    a: u64,
                }
            },
            "`rename` is not supported on array struct fields",
        );
        assert_error(
            quote! {
                #[cbor(array)]
                #[cbor(rename_all = "camelCase")]
                struct S {
                    a: u64,
                }
            },
            "`rename_all` has no effect on array structs",
        );
        assert_error(
            quote! {
                #[cbor(array)]
                #[cbor(declaration_order)]
                struct S {
                    a: u64,
                }
            },
            "`declaration_order` has no effect on array structs",
        );
        assert_error(
            quote! {
                #[cbor(array)]
                #[cbor(deny_unknown_fields)]
                struct S {
                    a: u64,
                }
            },
            "`deny_unknown_fields` has no effect on array structs",
        );
        assert_error(
            quote! {
                #[cbor(rename_all = "camelCase")]
                struct S {
                    #[cbor(key = 0)]
                    a: u64,
                }
            },
            "`rename_all` has no effect on integer-keyed structs",
        );
        assert_error(
            quote! {
                #[cbor(index_only)]
                struct S {
                    a: u64,
                }
            },
            "`index_only` requires an enum",
        );
    }

    #[test]
    fn remaining_supported_combinations_still_expand() {
        assert_ok(quote! {
            #[cbor(tagged)]
            enum E {
                V {
                    #[cbor(key = 0)]
                    a: u64,
                },
            }
        });
        assert_ok(quote! {
            #[cbor(index_only)]
            enum E {
                #[cbor(index = 3)]
                V,
            }
        });
        assert_ok(quote! {
            enum E {
                V {
                    #[cbor(rename = "a")]
                    a: u64,
                },
            }
        });
        assert_ok(quote! {
            #[cbor(rename_all = "camelCase")]
            enum E {
                V {
                    #[cbor(key = 0)]
                    a: u64,
                },
            }
        });
    }
}
