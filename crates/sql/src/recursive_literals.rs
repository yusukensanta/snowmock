//! The columns of a recursive CTE that its steps write as a number or a `NULL`.
//!
//! Snowflake gives such a column the type that holds the anchor's and the step's
//! (recorded 2026-12-31, #1550): `7` and `100` are a `NUMBER(3,0)`, `1.25` and `2.5` a
//! `NUMBER(3,2)`, and beside a `NULL` the anchor's type stays. The engine takes the
//! anchor's type alone, so where both are written, both are cast to that type.
//! Not where its own `SELECT` uses the column by its alias: `x / 3` beside `7 x` counts
//! with the number as it is written. A text made of the alias alone is still that of the
//! type: `x::VARCHAR` is `7.00` beside a step of `1.25` (recorded 2027-01-01, #1594).
//! Any other column that a step doesn't just copy has 38 digits: whether it grows
//! is not seen in the text.

use std::ops::ControlFlow;

use sqlparser::ast::{
    BinaryOperator, CastKind, DataType, ExactNumberInfo, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, Ident, Query, Select, SelectItem, SetExpr, UnaryOperator,
    Value, Visitor,
};

use crate::walk::Visit;

/// What a term writes in a column.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Written {
    Null,
    /// A number, with its digits and places.
    Number(u8, u8),
}

fn written(expr: &Expr) -> Option<Written> {
    match expr {
        Expr::Nested(inner) => written(inner),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: inner,
        } => written(inner).filter(|w| *w != Written::Null),
        // Unary plus counts as `ABS` does (`NUMBER(max(p, s+2), s)`).
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr: inner,
        } => written(inner).map(plus),
        Expr::Value(value) => match &value.value {
            Value::Null => Some(Written::Null),
            Value::Number(text, _) => {
                crate::query::number_in_text(text).map(|(p, s)| Written::Number(p, s))
            }
            _ => None,
        },
        _ => None,
    }
}

/// What `+` makes of `written`.
fn plus(written: Written) -> Written {
    match written {
        Written::Null => Written::Number(2, 0),
        Written::Number(p, s) => Written::Number(p.max(s.saturating_add(2)).min(38), s),
    }
}

/// The type that holds both.
fn holds(a: (u8, u8), b: (u8, u8)) -> Option<(u8, u8)> {
    let scale = a.1.max(b.1);
    let whole = a.0.saturating_sub(a.1).max(b.0.saturating_sub(b.1));
    let precision = whole.checked_add(scale)?;
    (precision <= 38).then_some((precision, scale))
}

fn selects<'a>(body: &'a mut SetExpr, found: &mut Vec<&'a mut Select>) -> bool {
    match body {
        SetExpr::Select(select) => {
            found.push(select);
            true
        }
        SetExpr::SetOperation { left, right, .. } => selects(left, found) && selects(right, found),
        SetExpr::Query(query) => selects(&mut query.body, found),
        _ => false,
    }
}

fn item(select: &mut Select, at: usize) -> Option<&mut Expr> {
    match select.projection.get_mut(at)? {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    }
}

/// Whether `select` uses its item at `at` by the alias.
fn uses_alias(select: &Select, at: usize) -> bool {
    let Some(SelectItem::ExprWithAlias { alias, .. }) = select.projection.get(at) else {
        return false;
    };
    let alias = canon(alias);
    crate::walk::visit_expressions(select, |expr| match expr {
        Expr::Identifier(name) if canon(name) == alias => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// `expr` as `NUMBER(precision, scale)`.
fn cast(expr: &mut Expr, (precision, scale): (u8, u8)) {
    let own = std::mem::replace(expr, Expr::value(Value::Null));
    *expr = Expr::Cast {
        kind: CastKind::Cast,
        expr: Box::new(own),
        data_type: DataType::Decimal(ExactNumberInfo::PrecisionAndScale(
            precision.into(),
            scale.into(),
        )),
        format: None,
    };
}

/// Casts the alias of the item at `at` to `ty`, which has more places than its number,
/// where `select` makes a text of it and of nothing computed from it: a cast to a string,
/// `TO_CHAR` without a format, `||`, and what takes a text, such as `LPAD` or `LIKE`. What is computed from it counts with
/// the number as written. Only without a `FROM`, whose columns would come first.
fn texts_of_alias(select: &mut Select, at: usize, ty: (u8, u8)) {
    let Some(SelectItem::ExprWithAlias { expr, alias }) = select.projection.get(at) else {
        return;
    };
    let Some(Written::Number(_, places)) = written(expr) else {
        return;
    };
    if places >= ty.1 || !select.from.is_empty() {
        return;
    }
    let alias = canon(alias);
    let as_text = |operand: &mut Expr| {
        let mut inner = &mut *operand;
        while let Expr::Nested(e)
        | Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: e,
        } = inner
        {
            inner = &mut **e;
        }
        if matches!(inner, Expr::Identifier(name) if canon(name) == alias) {
            cast(inner, ty);
        }
    };
    for item in &mut select.projection {
        if let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } = item {
            texts_in(expr, &as_text);
        }
    }
    // The list filters by the same text.
    if let Some(condition) = &mut select.selection {
        texts_in(condition, &as_text);
    }
}

/// Applies `as_text` to the operands in `node` of which a text is made as they are. Not in
/// a node with a subquery or a lambda, which can have a name of their own that is the alias.
fn texts_in(node: &mut Expr, as_text: &impl Fn(&mut Expr)) {
    let own_names = Visit::visit(node, &mut OwnNames);
    if own_names.is_break() {
        return;
    }
    let _: ControlFlow<()> = crate::walk::visit_expressions_mut(node, |expr| {
        match expr {
            Expr::Cast {
                expr, data_type, ..
            } if is_string(data_type) => as_text(expr),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::StringConcat,
                right,
            } => {
                as_text(left);
                as_text(right);
            }
            Expr::Function(f) => texts_of_call(f, as_text),
            // The parser reads these calls and conditions as their own kind.
            Expr::Substring { expr, .. } => as_text(expr),
            Expr::Trim {
                expr,
                trim_what,
                trim_characters,
                ..
            } => {
                as_text(expr);
                if let Some(what) = trim_what {
                    as_text(what);
                }
                trim_characters.iter_mut().flatten().for_each(as_text);
            }
            Expr::Position { expr, r#in }
            | Expr::Like {
                expr,
                pattern: r#in,
                ..
            }
            | Expr::ILike {
                expr,
                pattern: r#in,
                ..
            }
            | Expr::RLike {
                expr,
                pattern: r#in,
                ..
            } => {
                as_text(expr);
                as_text(r#in);
            }
            _ => {}
        }
        ControlFlow::Continue(())
    });
}

/// Breaks at a subquery or a lambda.
struct OwnNames;

impl Visitor for OwnNames {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        ControlFlow::Break(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if matches!(expr, Expr::Lambda(_)) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

/// Where the function `name` takes a text, as the places of its arguments.
fn text_arguments(name: &str, count: usize) -> &'static [usize] {
    match name {
        // All of them; the third of `CHARINDEX` and `POSITION` is a number, which is the
        // same with places.
        "CHARINDEX" | "CONCAT" | "CONCAT_WS" | "CONTAINS" | "ENDSWITH" | "LTRIM" | "POSITION"
        | "REPLACE" | "RTRIM" | "SPLIT" | "STARTSWITH" | "TRANSLATE" | "TRIM" => {
            &[0, 1, 2, 3, 4, 5, 6, 7]
        }
        "INSERT" => &[0, 3],
        "LPAD" | "RPAD" => &[0, 2],
        "REGEXP_REPLACE" => &[0, 1, 2],
        // What follows the second is a number or the letters of the flags.
        "EDITDISTANCE"
        | "JAROWINKLER_SIMILARITY"
        | "REGEXP_COUNT"
        | "REGEXP_EXTRACT_ALL"
        | "REGEXP_INSTR"
        | "REGEXP_LIKE"
        | "REGEXP_SUBSTR"
        | "REGEXP_SUBSTR_ALL"
        | "RLIKE"
        | "SPLIT_PART"
        | "STRTOK"
        | "STRTOK_TO_ARRAY" => &[0, 1],
        // The separator.
        "ARRAY_TO_STRING" => &[1],
        "TO_CHAR" | "TO_VARCHAR" if count == 1 => &[0],
        "BASE64_ENCODE" | "BIT_LENGTH" | "HEX_ENCODE" | "INITCAP" | "LEFT" | "LEN" | "LENGTH"
        | "LOWER" | "MD5" | "MD5_BINARY" | "MD5_HEX" | "MD5_NUMBER_LOWER64"
        | "MD5_NUMBER_UPPER64" | "OCTET_LENGTH" | "REPEAT" | "REVERSE" | "RIGHT"
        | "RTRIMMED_LENGTH" | "SHA1" | "SHA1_BINARY" | "SHA1_HEX" | "SHA2" | "SHA2_BINARY"
        | "SHA2_HEX" | "SUBSTR" | "SUBSTRING" | "UPPER" => &[0],
        _ => &[],
    }
}

/// Applies `as_text` to the arguments of which `f` makes a text as they are.
fn texts_of_call(f: &mut Function, as_text: impl Fn(&mut Expr)) {
    let name = f.name.to_string().to_ascii_uppercase();
    let FunctionArguments::List(list) = &mut f.args else {
        return;
    };
    let texts = text_arguments(&name, list.args.len());
    for (at, arg) in list.args.iter_mut().enumerate() {
        if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = arg
            && (texts.contains(&at) || name.starts_with("CONCAT"))
        {
            as_text(e);
        }
    }
}

fn is_string(data_type: &DataType) -> bool {
    let name = data_type.to_string().to_ascii_uppercase();
    let name = name.split('(').next().unwrap_or_default().trim();
    matches!(
        name,
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" | "CHARACTER VARYING" | "NVARCHAR"
    )
}

fn canon(ident: &Ident) -> String {
    let mut ident = ident.clone();
    crate::query::canon_ident(&mut ident);
    ident.value
}

/// Casts the numbers of each column that all terms of a recursive CTE with the
/// anchor `anchor` and the steps `steps` write to the type that holds them. Whether
/// each of the `width` columns keeps the type that its anchor has now.
pub(crate) fn settle(anchor: &mut SetExpr, steps: &mut SetExpr, width: usize) -> Vec<bool> {
    let (mut first, mut later) = (Vec::new(), Vec::new());
    let mut kept = vec![false; width];
    if !selects(anchor, &mut first) || !selects(steps, &mut later) {
        return kept;
    }
    // A `*` puts the columns behind it at places of their own.
    let plain = |select: &&mut Select| {
        select.projection.len() == width
            && select.projection.iter().all(|item| {
                matches!(
                    item,
                    SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. }
                )
            })
    };
    if !first.iter().chain(&later).all(plain) {
        return kept;
    }
    for (at, kept) in kept.iter_mut().enumerate() {
        let of = |terms: &mut Vec<&mut Select>| -> Vec<Option<Written>> {
            terms
                .iter_mut()
                .map(|select| item(select, at).and_then(|expr| written(expr)))
                .collect()
        };
        let (anchors, steps) = (of(&mut first), of(&mut later));
        if anchors.len() == 1 && steps.iter().all(|w| *w == Some(Written::Null)) {
            *kept = true;
            continue;
        }
        let mut ty = None;
        let all = anchors.iter().chain(&steps).all(|w| match w {
            Some(Written::Null) => true,
            Some(Written::Number(p, s)) => {
                ty = match ty {
                    None => Some((*p, *s)),
                    Some(before) => match holds(before, (*p, *s)) {
                        Some(both) => Some(both),
                        None => return false,
                    },
                };
                true
            }
            None => false,
        });
        let (true, Some((precision, scale))) = (all, ty) else {
            continue;
        };
        if first.iter().chain(&later).any(|s| uses_alias(s, at)) {
            for select in &mut first {
                texts_of_alias(select, at, (precision, scale));
            }
            continue;
        }
        for select in first.iter_mut().chain(&mut later) {
            if let Some(expr) = item(select, at) {
                cast(expr, (precision, scale));
            }
        }
        *kept = true;
    }
    kept
}
