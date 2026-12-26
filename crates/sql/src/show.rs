//! USE, SHOW and DESCRIBE.

use snowmock_catalog::show::{ShowFilter, checked_limit};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    DescribeAlias, Expr, ShowStatementFilter, ShowStatementFilterPosition,
    ShowStatementInParentType, ShowStatementOptions, Statement, Use, Value as AstValue,
};

use crate::names::obj_name;
use crate::{Compiled, SecondaryRoles, ShowScope, UseTarget};

fn string_value(v: &sqlparser::ast::ValueWithSpan) -> SfResult<String> {
    match &v.value {
        AstValue::SingleQuotedString(s) => Ok(s.clone()),
        other => Err(SfError::not_supported(format!("SHOW option value {other}"))),
    }
}

fn filter(opts: &ShowStatementOptions) -> SfResult<ShowFilter> {
    let like = match &opts.filter_position {
        None => None,
        Some(ShowStatementFilterPosition::Infix(f) | ShowStatementFilterPosition::Suffix(f)) => {
            match f {
                ShowStatementFilter::Like(p) | ShowStatementFilter::ILike(p) => Some(p.clone()),
                other => return Err(SfError::not_supported(format!("SHOW ... {other}"))),
            }
        }
    };
    let limit = match &opts.limit {
        None => None,
        Some(Expr::Value(v)) => match &v.value {
            AstValue::Number(n, _) => Some(checked_limit(n)?),
            _ => return Err(SfError::not_supported("non-numeric LIMIT")),
        },
        Some(_) => return Err(SfError::not_supported("non-literal LIMIT")),
    };
    Ok(ShowFilter {
        like,
        starts_with: opts.starts_with.as_ref().map(string_value).transpose()?,
        limit,
        after: opts.limit_from.as_ref().map(string_value).transpose()?,
    })
}

fn scope(opts: &ShowStatementOptions) -> SfResult<ShowScope> {
    let Some(show_in) = &opts.show_in else {
        return Ok(ShowScope::Default);
    };
    let name = show_in.parent_name.as_ref();
    Ok(match (&show_in.parent_type, name) {
        (Some(ShowStatementInParentType::Account), _) => ShowScope::Account,
        (Some(ShowStatementInParentType::Database), None) => ShowScope::CurrentDatabase,
        (Some(ShowStatementInParentType::Database), Some(n)) => {
            ShowScope::Database(obj_name(n, 1)?)
        }
        (Some(ShowStatementInParentType::Schema), None) => ShowScope::CurrentSchema,
        (Some(ShowStatementInParentType::Schema) | None, Some(n)) => {
            ShowScope::Schema(obj_name(n, 2)?)
        }
        _ => return Err(SfError::not_supported("this SHOW ... IN scope")),
    })
}

fn no_history(history: bool) -> SfResult<()> {
    if history {
        Err(SfError::not_supported("SHOW ... HISTORY"))
    } else {
        Ok(())
    }
}

/// Compiles USE, SHOW and DESCRIBE statements, or returns `None` for others.
pub(crate) fn compile(stmt: &Statement) -> Option<SfResult<Compiled>> {
    Some(match stmt {
        Statement::Use(u) => (|| {
            Ok(Compiled::Use(match u {
                Use::Database(n) => UseTarget::Database(obj_name(n, 1)?),
                Use::Schema(n) => UseTarget::Schema(obj_name(n, 2)?),
                Use::Warehouse(n) => UseTarget::Warehouse(obj_name(n, 1)?),
                Use::Role(n) => UseTarget::Role(obj_name(n, 1)?),
                Use::SecondaryRoles(roles) => UseTarget::SecondaryRoles(match roles {
                    sqlparser::ast::SecondaryRoles::All => SecondaryRoles::All,
                    sqlparser::ast::SecondaryRoles::None => SecondaryRoles::None,
                    sqlparser::ast::SecondaryRoles::List(names) => {
                        SecondaryRoles::List(names.iter().map(crate::names::canon).collect())
                    }
                }),
                // `USE x` means a database; `USE x.y` a schema.
                Use::Object(n) => {
                    let name = obj_name(n, 2)?;
                    if name.0.len() == 1 {
                        UseTarget::Database(name)
                    } else {
                        UseTarget::Schema(name)
                    }
                }
                other => return Err(SfError::not_supported(format!("{other}"))),
            }))
        })(),
        Statement::ShowDatabases {
            terse,
            history,
            show_options,
            ..
        } => no_history(*history)
            .and_then(|()| {
                if show_options.show_in.is_some() {
                    return Err(SfError::not_supported("SHOW DATABASES IN ..."));
                }
                Ok(Compiled::ShowDatabases(filter(show_options)?))
            })
            .map(|shown| if *terse { shown.terse() } else { shown }),
        Statement::ShowSchemas {
            terse,
            history,
            show_options,
            ..
        } => no_history(*history)
            .and_then(|()| {
                Ok(Compiled::ShowSchemas {
                    scope: scope(show_options)?,
                    filter: filter(show_options)?,
                })
            })
            .map(|shown| if *terse { shown.terse() } else { shown }),
        Statement::ShowTables {
            terse,
            history,
            external,
            show_options,
            ..
        } => no_history(*history)
            .and_then(|()| {
                if *external {
                    return Err(SfError::not_supported("SHOW EXTERNAL TABLES"));
                }
                Ok(Compiled::ShowTables {
                    scope: scope(show_options)?,
                    filter: filter(show_options)?,
                })
            })
            .map(|shown| if *terse { shown.terse() } else { shown }),
        Statement::ExplainTable {
            describe_alias: DescribeAlias::Describe | DescribeAlias::Desc,
            table_name,
            ..
        } => obj_name(table_name, 3).map(Compiled::DescribeTable),
        _ => return None,
    })
}
