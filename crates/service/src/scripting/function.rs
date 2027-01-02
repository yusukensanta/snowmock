//! Functions whose body is a block. The engine hands their arguments to
//! [`BlockFunctions`] and gets a value for each row.
//!
//! Such a block has no statements of SQL, only expressions (recorded 2026-12-26), so it
//! needs nothing of the session that the text of the call doesn't have. It runs in a
//! service of its own, without tables: the engine of the statement waits for it, and
//! couldn't run its expressions meanwhile.

use std::collections::BTreeMap;
use std::sync::Arc;

use snowmock_sql::SecondaryRoles;

use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value, VirtualClock, stack};
use snowmock_sql::script;

use super::{Returns, Run, Scope, Variable};
use crate::catalog_exec::CatalogExec;
use crate::{Life, Service, Session, SessionContext, temporary, txn, variables};

/// What the call of a function has for the block: all but the arguments.
pub(crate) fn text(
    exec: &CatalogExec<'_>,
    home: [&str; 2],
    body: &str,
    (parameters, returns): (&[(String, &SfType)], SfType),
    is_strict: bool,
) -> String {
    let names: Vec<&String> = parameters.iter().map(|(name, _)| name).collect();
    let types: Vec<String> = parameters.iter().map(|(_, ty)| ty.to_string()).collect();
    serde_json::json!({
        "body": body,
        "names": names,
        "types": types,
        "returns": returns.to_string(),
        "strict": is_strict,
        "home": home,
        "account": exec.facts.account,
        "client": exec.facts.client,
        "ip_address": exec.facts.ip_address,
        "statement": exec.facts.statement,
        "user": exec.context.user,
        "role": exec.context.role,
        "secondary_roles": match &exec.context.secondary_roles {
            SecondaryRoles::All => serde_json::json!(true),
            SecondaryRoles::None => serde_json::json!(false),
            SecondaryRoles::List(names) => serde_json::json!(names),
        },
        "warehouse": exec.context.warehouse,
        "parameters": exec.session_parameters,
        "now": exec.now.as_micros(),
    })
    .to_string()
}

/// Functions that read what the block's own service doesn't have: the roles in the
/// catalog, and the transaction.
const OF_THE_SESSION: [&str; 7] = [
    "CURRENT_AVAILABLE_ROLES",
    "CURRENT_SECONDARY_ROLES",
    "CURRENT_TRANSACTION",
    "LAST_TRANSACTION",
    "IS_ROLE_IN_SESSION",
    // A function has its own service, in which no statement runs.
    "SYSTEM$CANCEL_ALL_QUERIES",
    "SYSTEM$CANCEL_QUERY",
];

/// The function of a call, from its [`text`].
struct Function {
    body: String,
    parameters: Vec<(String, SfType)>,
    returns: SfType,
    is_strict: bool,
    account: String,
    client: Option<String>,
    ip_address: Option<String>,
    statement: String,
    context: SessionContext,
    session_parameters: BTreeMap<String, String>,
    now: Timestamp,
}

impl Function {
    fn read(text: &str) -> Option<Self> {
        let json: serde_json::Value = serde_json::from_str(text).ok()?;
        let text = |key: &str| json.get(key)?.as_str().map(str::to_string);
        let texts = |key: &str| -> Option<Vec<String>> {
            let all = json.get(key)?.as_array()?.iter();
            all.map(|v| v.as_str().map(str::to_string)).collect()
        };
        let flag = |key: &str| json.get(key)?.as_bool();
        let types = texts("types")?.into_iter();
        let types = types.map(|ty| snowmock_sql::type_of(&ty).ok());
        let mut home = texts("home")?.into_iter();
        let given = json.get("parameters")?.as_object()?.iter();
        Some(Self {
            body: text("body")?,
            parameters: texts("names")?
                .into_iter()
                .zip(types)
                .map(|(name, ty)| Some((name, ty?)))
                .collect::<Option<_>>()?,
            returns: snowmock_sql::type_of(&text("returns")?).ok()?,
            is_strict: flag("strict")?,
            account: text("account")?,
            client: text("client"),
            ip_address: text("ip_address"),
            statement: text("statement")?,
            context: SessionContext {
                user: text("user")?,
                role: text("role")?,
                secondary_roles: match flag("secondary_roles") {
                    Some(true) => SecondaryRoles::All,
                    Some(false) => SecondaryRoles::None,
                    None => SecondaryRoles::List(texts("secondary_roles")?),
                },
                warehouse: text("warehouse"),
                database: home.next(),
                schema: home.next(),
            },
            session_parameters: given
                .map(|(name, value)| Some((name.clone(), value.as_str()?.to_string())))
                .collect::<Option<_>>()?,
            now: Timestamp::from_micros(json.get("now")?.as_i64()?),
        })
    }

    fn values(&self, rows: Vec<Vec<Value>>) -> SfResult<Vec<Value>> {
        let service = Service::new(Arc::new(VirtualClock::starting_at(self.now)));
        let mut session = Session {
            running: snowmock_core::cancel::current(),
            next_id: None,
            naming: crate::statements::Naming::default(),
            ahead: crate::running::Ahead::default(),
            part_of_a_statement: true,
            id: 0,
            account: self.account.clone(),
            client: self.client.clone(),
            ip_address: self.ip_address.clone(),
            statement: self.statement.clone(),
            user: self.context.user.clone(),
            master_token: String::new(),
            context: self.context.clone(),
            parameters: self.session_parameters.clone(),
            overridden: std::collections::BTreeMap::new(),
            variables: variables::Variables::new(),
            queries: Vec::new(),
            statuses: Arc::default(),
            running_texts: crate::RunningTexts::default(),
            blocks: 0,
            owners_rights: false,
            txn: txn::Transaction::default(),
            life: Life::Open,
            temporary: temporary::Temporary::new(&service.temporary),
        };
        if let Some(name) = script::reads_session_variables(&self.body) {
            return Err(SfError::not_supported(format!(
                "the session variable ${name} in a function whose body is a block"
            )));
        }
        if let Some(name) = script::names_one_of(&self.body, &OF_THE_SESSION) {
            return Err(SfError::not_supported(format!(
                "{name} in a function whose body is a block"
            )));
        }
        let mut block = script::function_block(&self.body, true)?;
        Run::new(&service, &mut session).check(
            &mut block,
            &mut Vec::new(),
            self.parameters.iter().cloned().collect(),
        )?;
        let mut values = Vec::with_capacity(rows.len());
        for row in rows {
            if self.is_strict && row.contains(&Value::Null) {
                values.push(Value::Null);
                continue;
            }
            let mut run = Run::new(&service, &mut session);
            run.returns = Some(Returns::Value(self.returns));
            let arguments = self.parameters.iter().zip(row).map(|((name, ty), value)| {
                let variable = Variable {
                    ty: *ty,
                    value,
                    first: None,
                    element: None,
                };
                (name.clone(), variable)
            });
            run.scopes.push(Scope {
                variables: arguments.collect(),
                ..Scope::default()
            });
            let returned = run.run_all(&block)?;
            let value = returned.and_then(|returned| returned.rows.into_iter().next()?.pop());
            values.push(value.unwrap_or(Value::Null));
        }
        Ok(values)
    }
}

/// Runs the blocks of functions for the engine.
#[derive(Debug)]
pub(crate) struct BlockFunctions;

/// Fails for what a call finds before it runs: a name in the block that is unknown.
pub(crate) fn check(text: &str) -> SfResult<()> {
    snowmock_exec::BlockFunctions::call(&BlockFunctions, text, Vec::new()).map(drop)
}

impl snowmock_exec::BlockFunctions for BlockFunctions {
    fn call(&self, function: &str, rows: Vec<Vec<Value>>) -> SfResult<Vec<Value>> {
        let function = Function::read(function)
            .ok_or_else(|| SfError::internal("a function whose text can't be read"))?;
        stack::on_stack(stack::STATEMENT, || function.values(rows))?
    }
}
