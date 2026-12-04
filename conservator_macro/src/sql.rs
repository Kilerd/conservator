use std::collections::HashMap;
use std::str::FromStr;

use itertools::Itertools;
use proc_macro2::Span;
use quote::{format_ident, quote};
use strum::EnumString;
use syn::spanned::Spanned;
use syn::{
    AngleBracketedGenericArguments, Expr, ItemFn, Lit, PathArguments, ReturnType, Stmt, Type,
    parse2,
};

fn parse_dollar_quote_tag(bytes: &[u8], start: usize) -> Option<usize> {
    debug_assert_eq!(bytes[start], b'$');
    let len = bytes.len();
    if start + 1 >= len {
        return None;
    }
    if bytes[start + 1] == b'$' {
        return Some(start + 2);
    }
    if !(bytes[start + 1].is_ascii_alphabetic() || bytes[start + 1] == b'_') {
        return None;
    }
    let mut idx = start + 2;
    while idx < len && (bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'_') {
        idx += 1;
    }
    if idx < len && bytes[idx] == b'$' {
        Some(idx + 1)
    } else {
        None
    }
}

/// Replace `:param_name` placeholders with PostgreSQL positional parameters (`$1`, `$2`, ...)
/// in a single lexical pass.
///
/// Preserves SQL literals (`'...'`, `E'...'`, `$$...$$`), quoted identifiers (`"..."`),
/// line/block comments (`--`, `/* ... */`), PostgreSQL casts (`::type`), and numeric array
/// slices (`[1:3]`). Parameter indices are deterministic (assigned in first-appearance order)
/// and repeated references to the same parameter reuse the same `$N` placeholder without
/// prefix collisions.
///
/// Returns `Err` if manual positional placeholders (`$1`, `$2`, ...) appear outside literals
/// and comments, preventing accidental mixing with `:param` placeholders.
fn replace_named_params(sql: &str) -> Result<(String, Vec<String>), &'static str> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut params: Vec<String> = Vec::new();
    let mut param_indices: HashMap<String, usize> = HashMap::new();
    let mut has_positional_param = false;
    let mut i = 0;

    while i < len {
        match bytes[i] {
            // Single-quoted string literal ('...'), including PostgreSQL E'...' escape strings.
            b'\'' => {
                let is_escape_str = i > 0
                    && matches!(bytes[i - 1], b'e' | b'E')
                    && (i == 1 || !(bytes[i - 2].is_ascii_alphanumeric() || bytes[i - 2] == b'_'));
                let start = i;
                i += 1;
                while i < len {
                    if is_escape_str && bytes[i] == b'\\' && i + 1 < len {
                        let ch = sql[i + 1..].chars().next().unwrap();
                        i += 1 + ch.len_utf8();
                        continue;
                    }
                    if bytes[i] == b'\'' {
                        i += 1;
                        if i < len && bytes[i] == b'\'' {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                out.push_str(&sql[start..i]);
            }
            // Double-quoted identifier ("...").
            b'"' => {
                let start = i;
                i += 1;
                while i < len {
                    if bytes[i] == b'"' {
                        i += 1;
                        if i < len && bytes[i] == b'"' {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                out.push_str(&sql[start..i]);
            }
            // Line comment (-- ... \n).
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                let start = i;
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                out.push_str(&sql[start..i]);
            }
            // Block comment (/* ... */), supporting PostgreSQL nested comments.
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                let start = i;
                i += 2;
                let mut depth = 1usize;
                while i < len && depth > 0 {
                    if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                out.push_str(&sql[start..i]);
            }
            // Dollar-quoted string ($tag$...$tag$), positional parameter ($1), or `$` inside an identifier.
            // Per PostgreSQL's lexer, `$` immediately following an identifier character
            // ([A-Za-z0-9_$] or non-ASCII) is part of the identifier (e.g., `a$b$c`, `col$1`),
            // never a dollar-quote delimiter or positional placeholder.
            b'$' => {
                let prev_is_ident_char = i > 0
                    && (bytes[i - 1].is_ascii_alphanumeric()
                        || bytes[i - 1] == b'_'
                        || bytes[i - 1] == b'$'
                        || bytes[i - 1] >= 0x80);
                if prev_is_ident_char {
                    out.push('$');
                    i += 1;
                } else if let Some(tag_end) = parse_dollar_quote_tag(bytes, i) {
                    let tag = &bytes[i..tag_end];
                    let start = i;
                    let mut scan = tag_end;
                    let mut closed = false;
                    while scan + tag.len() <= len {
                        if &bytes[scan..scan + tag.len()] == tag {
                            scan += tag.len();
                            closed = true;
                            break;
                        }
                        scan += 1;
                    }
                    if closed {
                        out.push_str(&sql[start..scan]);
                        i = scan;
                    } else {
                        out.push('$');
                        i += 1;
                    }
                } else if i + 1 < len && bytes[i + 1].is_ascii_digit() {
                    has_positional_param = true;
                    out.push('$');
                    i += 1;
                } else {
                    out.push('$');
                    i += 1;
                }
            }
            // Colon: PostgreSQL cast (::), named parameter (:ident), or literal colon.
            b':' => {
                if i + 1 < len && bytes[i + 1] == b':' {
                    out.push_str("::");
                    i += 2;
                } else if i + 1 < len
                    && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
                {
                    let ident_start = i + 1;
                    let mut ident_end = ident_start + 1;
                    while ident_end < len
                        && (bytes[ident_end].is_ascii_alphanumeric() || bytes[ident_end] == b'_')
                    {
                        ident_end += 1;
                    }
                    let name = &sql[ident_start..ident_end];
                    let param_idx = match param_indices.get(name) {
                        Some(&idx) => idx,
                        None => {
                            params.push(name.to_string());
                            let idx = params.len();
                            param_indices.insert(name.to_string(), idx);
                            idx
                        }
                    };
                    out.push('$');
                    out.push_str(&param_idx.to_string());
                    i = ident_end;
                } else {
                    out.push(':');
                    i += 1;
                }
            }
            _ => {
                let ch = sql[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    if has_positional_param {
        return Err(
            "positional placeholders ($1, $2, ...) are not supported in #[sql] and cannot be \
             mixed with named parameters (:param); use :param placeholders instead",
        );
    }

    Ok((out, params))
}

fn is_unit_type(ty: &Type) -> bool {
    matches!(ty, Type::Tuple(tuple) if tuple.elems.is_empty())
}

fn is_u64_type(ty: &Type) -> bool {
    matches!(ty, Type::Path(syn::TypePath { qself: None, path }) if path.is_ident("u64"))
}

fn extract_inner_type<'a>(ty: &'a Type, wrapper: &'a str) -> Option<&'a Type> {
    let Type::Path(syn::TypePath { qself: None, path }) = ty else {
        return None;
    };
    let segment = path.segments.last()?;
    if segment.ident != wrapper {
        return None;
    }
    let PathArguments::AngleBracketed(AngleBracketedGenericArguments { args, .. }) =
        &segment.arguments
    else {
        return None;
    };
    match args.first() {
        Some(syn::GenericArgument::Type(inner_type)) => Some(inner_type),
        _ => None,
    }
}

#[derive(Debug, EnumString)]
#[strum(serialize_all = "snake_case")]
enum Action {
    Fetch,
    Exists,
    Find,
    FetchAll,
    Execute,
    Scalar,
}

enum ActionSpec {
    Fetch(proc_macro2::TokenStream),
    Exists,
    Find(proc_macro2::TokenStream),
    FetchAll(proc_macro2::TokenStream),
    ExecuteUnit,
    ExecuteCount,
    Scalar(proc_macro2::TokenStream),
    ScalarOpt(proc_macro2::TokenStream),
}

impl ActionSpec {
    fn build_conservator_query(&self, fields: &[String], sql: String) -> proc_macro2::TokenStream {
        let fields = fields
            .iter()
            .filter(|&field| !field.eq("executor"))
            .map(|field| format_ident!("{}", field))
            .collect_vec();

        match self {
            ActionSpec::Fetch(fetch_model) => {
                quote! {
                    let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![#(&#fields,)*];
                    let row = executor.query_one(#sql, &params).await?;
                    #fetch_model::from_row(&row)
                }
            }
            ActionSpec::Exists => {
                let exist_wrapper_sql = format!("select exists({})", sql);
                quote! {
                    let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![#(&#fields,)*];
                    executor.query_scalar(#exist_wrapper_sql, &params).await
                }
            }
            ActionSpec::Find(fetch_model) => {
                quote! {
                    let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![#(&#fields,)*];
                    match executor.query_opt(#sql, &params).await? {
                        Some(row) => Ok(Some(#fetch_model::from_row(&row)?)),
                        None => Ok(None),
                    }
                }
            }
            ActionSpec::FetchAll(fetch_model) => {
                quote! {
                    let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![#(&#fields,)*];
                    let rows = executor.query(#sql, &params).await?;
                    rows.iter().map(|row| #fetch_model::from_row(row)).collect()
                }
            }
            ActionSpec::ExecuteUnit => {
                quote! {
                    let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![#(&#fields,)*];
                    executor.execute(#sql, &params).await?;
                    Ok(())
                }
            }
            ActionSpec::ExecuteCount => {
                quote! {
                    let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![#(&#fields,)*];
                    executor.execute(#sql, &params).await
                }
            }
            ActionSpec::Scalar(scalar_type) => {
                quote! {
                    let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![#(&#fields,)*];
                    executor.query_scalar::<#scalar_type>(#sql, &params).await
                }
            }
            ActionSpec::ScalarOpt(inner_type) => {
                quote! {
                    let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![#(&#fields,)*];
                    match executor.query_opt(#sql, &params).await? {
                        Some(row) => row
                            .try_get::<_, Option<#inner_type>>(0)
                            .map_err(::conservator::Error::from),
                        None => Ok(None),
                    }
                }
            }
        }
    }
}

impl Action {
    fn extract_and_build_ret_type(
        &self,
        ident: &ReturnType,
    ) -> Result<(ActionSpec, proc_macro2::TokenStream), (Span, &'static str)> {
        let span = ident.span();
        match ident {
            ReturnType::Default => Err((span, "default return type does not support")),
            ReturnType::Type(_, inner) => match self {
                Action::Fetch => Ok((ActionSpec::Fetch(quote! {#inner}), quote! { #inner })),
                Action::Exists => Ok((ActionSpec::Exists, quote! { bool })),
                Action::Find => {
                    let Some(inner_type) = extract_inner_type(inner, "Option") else {
                        return Err((span, "find method need a option type"));
                    };
                    Ok((ActionSpec::Find(quote! {#inner_type}), quote! { #inner }))
                }
                Action::FetchAll => {
                    let Some(inner_type) = extract_inner_type(inner, "Vec") else {
                        return Err((span, "fetchall method need a vec type"));
                    };
                    Ok((
                        ActionSpec::FetchAll(quote! {#inner_type}),
                        quote! { #inner },
                    ))
                }
                Action::Execute => {
                    if is_u64_type(inner) {
                        Ok((ActionSpec::ExecuteCount, quote! { u64 }))
                    } else if is_unit_type(inner) {
                        Ok((ActionSpec::ExecuteUnit, quote! { () }))
                    } else {
                        Err((span, "execute method must return u64 or ()"))
                    }
                }
                Action::Scalar => {
                    if let Some(inner_type) = extract_inner_type(inner, "Option") {
                        Ok((
                            ActionSpec::ScalarOpt(quote! {#inner_type}),
                            quote! { #inner },
                        ))
                    } else {
                        Ok((ActionSpec::Scalar(quote! {#inner}), quote! { #inner }))
                    }
                }
            },
        }
    }
}

pub(crate) fn handler(
    args: proc_macro2::TokenStream,
    input: proc_macro2::TokenStream,
) -> Result<proc_macro2::TokenStream, (Span, &'static str)> {
    let arg = args.to_string();
    let action = match Action::from_str(&arg) {
        Ok(action) => action,
        Err(_) => return Err((args.span(), "unknown action type")),
    };

    let input_span = input.span();
    let method = match parse2::<ItemFn>(input) {
        Ok(func) => func,
        Err(_) => return Err((input_span, "unknown action type")),
    };

    let attrs = &method.attrs;
    let vis = &method.vis;
    let ident = &method.sig.ident;
    let inputs = &method.sig.inputs;

    let output = &method.sig.output;

    let (action_spec, return_type) = action.extract_and_build_ret_type(output)?;
    let body = &method.block;
    let mut rendered_body: Vec<proc_macro2::TokenStream> = Vec::with_capacity(body.stmts.len());
    for stmt in &body.stmts {
        let tokens = match stmt {
            Stmt::Expr(Expr::Lit(expr_lit)) => match &expr_lit.lit {
                Lit::Str(lit_str) => {
                    let (sql, matched_fields) = replace_named_params(&lit_str.value())
                        .map_err(|msg| (lit_str.span(), msg))?;
                    let query_stmt = action_spec.build_conservator_query(&matched_fields[..], sql);
                    quote!( #query_stmt)
                }
                _ => quote!( #stmt ),
            },
            _ => quote!( #stmt ),
        };
        rendered_body.push(tokens);
    }

    let inputs = if inputs.is_empty() {
        quote! {}
    } else if inputs.trailing_punct() {
        quote! { #inputs}
    } else {
        quote! { #inputs,}
    };
    let ret = quote! {
        #(#attrs)*
        #vis async fn #ident<E: ::conservator::Executor>(#inputs executor: &E) -> Result<#return_type, ::conservator::Error> {
            #(#rendered_body )*
        }
    };
    Ok(ret)
}

#[cfg(test)]
mod test {
    use crate::sql::handler;

    #[test]
    fn should_generate_fetch_sql_function() {
        use quote::quote;
        let args = quote! { find };
        let input = quote! {
            pub async fn find_user(email: &str) -> Option<UserEntity> {
                "select * from users where email = :email"
            }
        };

        let expected = quote! {
            pub async fn find_user<E: ::conservator::Executor>(
                email: &str,
                executor: &E
            ) -> Result<Option<UserEntity>, ::conservator::Error> {
                let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![&email,];
                match executor.query_opt("select * from users where email = $1", &params).await? {
                    Some(row) => Ok(Some(UserEntity::from_row(&row)?)),
                    None => Ok(None),
                }
            }
        };
        assert_eq!(
            expected.to_string(),
            handler(args, input).unwrap().to_string()
        );
    }

    #[test]
    fn should_generate_for_linked_domain() {
        use quote::quote;
        let args = quote! { find };
        let input = quote! {
            pub async fn find_user(&self) -> Option<UserEntity> {
                let id = self.id;
                "select * from users where email = :id"
            }
        };

        let expected = quote! {
            pub async fn find_user<E: ::conservator::Executor>(
                &self,
                executor: &E
            ) -> Result<Option<UserEntity>, ::conservator::Error> {
                let id = self.id;
                let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![&id,];
                match executor.query_opt("select * from users where email = $1", &params).await? {
                    Some(row) => Ok(Some(UserEntity::from_row(&row)?)),
                    None => Ok(None),
                }
            }
        };
        assert_eq!(
            expected.to_string(),
            handler(args, input).unwrap().to_string()
        );
    }

    #[test]
    fn args_with_tailing_comma() {
        use quote::quote;
        let args = quote! { find };
        let input = quote! {
            pub async fn find_user(id: i32, ) -> Option<UserEntity> {
                "select * from users where email = :id"
            }
        };

        let expected = quote! {
            pub async fn find_user<E: ::conservator::Executor>(
                id: i32,
                executor: &E
            ) -> Result<Option<UserEntity>, ::conservator::Error> {
                let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![&id,];
                match executor.query_opt("select * from users where email = $1", &params).await? {
                    Some(row) => Ok(Some(UserEntity::from_row(&row)?)),
                    None => Ok(None),
                }
            }
        };
        assert_eq!(
            expected.to_string(),
            handler(args, input).unwrap().to_string()
        );
    }

    #[test]
    fn args_without_tailing_comma() {
        use quote::quote;
        let args = quote! { find };
        let input = quote! {
            pub async fn find_user(id: i32 ) -> Option<UserEntity> {
                "select * from users where email = :id"
            }
        };

        let expected = quote! {
            pub async fn find_user<E: ::conservator::Executor>(
                id: i32,
                executor: &E
            ) -> Result<Option<UserEntity>, ::conservator::Error> {
                let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![&id,];
                match executor.query_opt("select * from users where email = $1", &params).await? {
                    Some(row) => Ok(Some(UserEntity::from_row(&row)?)),
                    None => Ok(None),
                }
            }
        };
        assert_eq!(
            expected.to_string(),
            handler(args, input).unwrap().to_string()
        );
    }

    #[test]
    fn should_work_with_pg_double_mark() {
        use quote::quote;
        let args = quote! { find };
        let input = quote! {
            pub async fn find_user() -> Option<UserEntity> {
                "select * from users where datetime + '14 days'::interval > now()"
            }
        };

        let expected = quote! {
            pub async fn find_user<E: ::conservator::Executor>(
                executor: &E
            ) -> Result<Option<UserEntity>, ::conservator::Error> {
                let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![];
                match executor.query_opt("select * from users where datetime + '14 days'::interval > now()", &params).await? {
                    Some(row) => Ok(Some(UserEntity::from_row(&row)?)),
                    None => Ok(None),
                }
            }
        };
        assert_eq!(
            expected.to_string(),
            handler(args, input).unwrap().to_string()
        );
    }

    #[test]
    fn should_not_corrupt_prefix_parameter_names() {
        use super::replace_named_params;

        let (sql1, params1) =
            replace_named_params("SELECT * FROM users WHERE name = :user AND id = :user_id")
                .unwrap();
        assert_eq!(sql1, "SELECT * FROM users WHERE name = $1 AND id = $2");
        assert_eq!(params1, vec!["user", "user_id"]);

        let (sql2, params2) =
            replace_named_params("SELECT * FROM users WHERE id = :user_id AND name = :user")
                .unwrap();
        assert_eq!(sql2, "SELECT * FROM users WHERE id = $1 AND name = $2");
        assert_eq!(params2, vec!["user_id", "user"]);
    }

    #[test]
    fn should_reuse_repeated_named_parameters() {
        use super::replace_named_params;

        let (sql, params) = replace_named_params(
            "SELECT * FROM users WHERE name = :term OR email = :term AND status = :status",
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT * FROM users WHERE name = $1 OR email = $1 AND status = $2"
        );
        assert_eq!(params, vec!["term", "status"]);
    }

    #[test]
    fn should_handle_param_at_start_and_with_casts() {
        use super::replace_named_params;

        let (sql, params) = replace_named_params(":first_val::text = :second_val::text").unwrap();
        assert_eq!(sql, "$1::text = $2::text");
        assert_eq!(params, vec!["first_val", "second_val"]);
    }

    #[test]
    fn should_skip_literals_comments_and_slices() {
        use super::replace_named_params;

        let (sql, params) = replace_named_params(
            "SELECT 'https://example.com:8080/:fake', 'it''s :fake', E'esc\\' :fake', \
             \"col:fake\", $$ :dollar_fake $1 $$, $tag$ :tagged_fake $2 $tag$, arr[1:3] \
             FROM t -- :line_comment $3\n \
             /* :block /* :nested $4 */ :still_block */ \
             WHERE id = :real_id",
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT 'https://example.com:8080/:fake', 'it''s :fake', E'esc\\' :fake', \
             \"col:fake\", $$ :dollar_fake $1 $$, $tag$ :tagged_fake $2 $tag$, arr[1:3] \
             FROM t -- :line_comment $3\n \
             /* :block /* :nested $4 */ :still_block */ \
             WHERE id = $1"
        );
        assert_eq!(params, vec!["real_id"]);
    }

    #[test]
    fn should_handle_ten_or_more_placeholders() {
        use super::replace_named_params;

        let (sql, params) = replace_named_params(
            "SELECT :p1, :p2, :p3, :p4, :p5, :p6, :p7, :p8, :p9, :p10, :p11, :p10, :p1",
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $10, $1"
        );
        assert_eq!(
            params,
            vec![
                "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10", "p11"
            ]
        );
    }

    #[test]
    fn should_not_treat_dollar_in_identifier_as_dollar_quote_or_positional_param() {
        use super::replace_named_params;

        let (sql, params) = replace_named_params(
            "SELECT a$b$c, :x, d$b$e FROM t WHERE col$1 = :y AND other$2 = :x",
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT a$b$c, $1, d$b$e FROM t WHERE col$1 = $2 AND other$2 = $1"
        );
        assert_eq!(params, vec!["x", "y"]);
    }

    #[test]
    fn should_reject_positional_placeholders_mixed_with_named_params() {
        use quote::quote;

        let args = quote! { find };
        let mixed = quote! {
            pub async fn bad_mixed(id: i32) -> Option<UserEntity> {
                "SELECT * FROM users WHERE id = $1 AND name = :id"
            }
        };
        let err = handler(args.clone(), mixed).unwrap_err();
        assert!(err.1.contains("positional placeholders"));

        let standalone = quote! {
            pub async fn bad_positional() -> Option<UserEntity> {
                "SELECT * FROM users WHERE id = $1"
            }
        };
        let err2 = handler(args, standalone).unwrap_err();
        assert!(err2.1.contains("positional placeholders"));
    }

    #[test]
    fn should_generate_execute_returning_u64_and_unit() {
        use quote::quote;

        let args = quote! { execute };
        let input_u64 = quote! {
            pub async fn mark_active(id: i32) -> u64 {
                "UPDATE users SET active = true WHERE id = :id"
            }
        };
        let expected_u64 = quote! {
            pub async fn mark_active<E: ::conservator::Executor>(
                id: i32,
                executor: &E
            ) -> Result<u64, ::conservator::Error> {
                let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![&id,];
                executor.execute("UPDATE users SET active = true WHERE id = $1", &params).await
            }
        };
        assert_eq!(
            expected_u64.to_string(),
            handler(args.clone(), input_u64).unwrap().to_string()
        );

        let input_unit = quote! {
            pub async fn mark_inactive(id: i32) -> () {
                "UPDATE users SET active = false WHERE id = :id"
            }
        };
        let expected_unit = quote! {
            pub async fn mark_inactive<E: ::conservator::Executor>(
                id: i32,
                executor: &E
            ) -> Result<(), ::conservator::Error> {
                let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![&id,];
                executor.execute("UPDATE users SET active = false WHERE id = $1", &params).await?;
                Ok(())
            }
        };
        assert_eq!(
            expected_unit.to_string(),
            handler(args.clone(), input_unit).unwrap().to_string()
        );

        let input_invalid = quote! {
            pub async fn bad_execute(id: i32) -> i32 {
                "DELETE FROM users WHERE id = :id"
            }
        };
        assert!(handler(args, input_invalid).is_err());
    }

    #[test]
    fn should_generate_scalar_required_and_optional() {
        use quote::quote;

        let args = quote! { scalar };
        let input_req = quote! {
            pub async fn count_users(active: bool) -> i64 {
                "SELECT COUNT(*) FROM users WHERE active = :active"
            }
        };
        let expected_req = quote! {
            pub async fn count_users<E: ::conservator::Executor>(
                active: bool,
                executor: &E
            ) -> Result<i64, ::conservator::Error> {
                let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![&active,];
                executor.query_scalar::<i64>("SELECT COUNT(*) FROM users WHERE active = $1", &params).await
            }
        };
        assert_eq!(
            expected_req.to_string(),
            handler(args.clone(), input_req).unwrap().to_string()
        );

        let input_opt = quote! {
            pub async fn find_user_name(id: i32) -> Option<String> {
                "SELECT name FROM users WHERE id = :id"
            }
        };
        let expected_opt = quote! {
            pub async fn find_user_name<E: ::conservator::Executor>(
                id: i32,
                executor: &E
            ) -> Result<Option<String>, ::conservator::Error> {
                let params: Vec<&(dyn ::tokio_postgres::types::ToSql + Sync)> = vec![&id,];
                match executor.query_opt("SELECT name FROM users WHERE id = $1", &params).await? {
                    Some(row) => row
                        .try_get::<_, Option<String>>(0)
                        .map_err(::conservator::Error::from),
                    None => Ok(None),
                }
            }
        };
        assert_eq!(
            expected_opt.to_string(),
            handler(args, input_opt).unwrap().to_string()
        );
    }
}
