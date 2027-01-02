//! Calls of functions written in SQL (`docs/internals/sql-functions.md`).
//!
//! As on Snowflake, the body of a function takes the place of each call before the
//! engine sees the statement. The steps, repeated until no call is left, since a
//! body and an argument can have calls too:
//!
//! 1. Find the function's overloads in the catalog.
//! 2. Ask the engine for the types of the arguments: the statement is planned with
//!    a stand-in for each call.
//! 3. Pick the overload, cast the arguments as Snowflake does, and put the body in.
//!
//! The trees are worked on by a thread with a stack of its own, as a statement
//! with bodies in it can be deeper than its text.

use std::collections::BTreeMap;

use snowmock_catalog::{CatalogObject, ColumnDef, CreateMode, MetadataStore, ObjectKey, routine};
use snowmock_core::stack::{self, on_stack};
use snowmock_core::{SfError, SfResult, SfType};
use snowmock_exec::{TableInput, stack_for};
use snowmock_sql::{
    CallValue, Filling, FunctionBody, FunctionCall, ObjName, SqlQuery, VariableRef, function_body,
    is_large,
};

use crate::catalog_exec::CatalogExec;
use crate::variables::Variables;
use crate::views::{Expanded, Full, Views, at_home, within};

/// The most calls that a statement has, with those in the bodies.
const MOST: usize = 1000;
/// The most expressions that the bodies add to a statement.
const LARGEST: usize = 20_000;
/// The most bodies that a call is in.
const DEEPEST: usize = 50;

/// A family of types: what tells overloads apart. Lengths and scales don't.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Number,
    Float,
    Varchar,
    Boolean,
    Date,
    Time,
    Ntz,
    Ltz,
    Tz,
    Variant,
    Object,
    Array,
    Binary,
    Uuid,
    /// Of a stored column only: no argument has it.
    Unknown,
}

fn family(ty: SfType) -> Family {
    match ty {
        SfType::Number { .. } => Family::Number,
        SfType::Float => Family::Float,
        SfType::Varchar { .. } => Family::Varchar,
        SfType::Binary { .. } => Family::Binary,
        SfType::Boolean => Family::Boolean,
        SfType::Date => Family::Date,
        SfType::Time { .. } => Family::Time,
        SfType::TimestampNtz { .. } => Family::Ntz,
        SfType::TimestampLtz { .. } => Family::Ltz,
        SfType::TimestampTz { .. } => Family::Tz,
        SfType::Variant => Family::Variant,
        SfType::Object => Family::Object,
        SfType::Array => Family::Array,
        SfType::Uuid => Family::Uuid,
        SfType::Unknown(_) => Family::Unknown,
    }
}

/// The parameter types that an argument of the type `from` (`None` for a NULL
/// without a type) is taken for, the best first. Recorded on 2026-12-26 with a
/// function for each type and an overloaded one for each pair of types.
fn taken_for(from: Option<SfType>) -> &'static [Family] {
    use Family::{
        Array, Binary, Boolean, Date, Float, Ltz, Ntz, Number, Object, Time, Tz, Uuid, Varchar,
        Variant,
    };
    match from.map(family) {
        Some(Family::Unknown) => &[],
        Some(Number) => &[Number, Float, Boolean, Variant, Varchar],
        Some(Float) => &[Float, Boolean, Variant, Varchar, Number],
        // A UUID before a DATE (recorded 2026-12-31).
        Some(Varchar) => &[
            Varchar, Boolean, Uuid, Date, Float, Ltz, Ntz, Tz, Number, Time,
        ],
        Some(Boolean) => &[Boolean, Varchar, Variant],
        Some(Date) => &[Date, Ltz, Ntz, Tz, Varchar],
        // A timestamp wins over a VARCHAR, and then fails (`001010`).
        Some(Time) => &[Time, Ltz, Ntz, Tz, Varchar],
        Some(Ntz) => &[Ntz, Ltz, Tz, Varchar, Date, Time],
        Some(Ltz) => &[Ltz, Tz, Ntz, Varchar, Date, Time],
        Some(Tz) => &[Tz, Varchar, Date, Time],
        Some(Variant) => &[
            Variant, Array, Boolean, Object, Varchar, Date, Time, Ltz, Ntz, Tz, Uuid, Float, Number,
        ],
        Some(Object) => &[Object, Variant],
        Some(Array) => &[Array, Variant],
        Some(Binary) => &[Binary],
        Some(Uuid) => &[Uuid, Variant, Varchar],
        None => &[
            Array, Binary, Boolean, Date, Number, Object, Float, Varchar, Time, Ltz, Ntz, Tz, Uuid,
            Variant,
        ],
    }
}

/// How well an argument of the type `from` fits a parameter of the type `to`: the
/// lower the better, `None` when it doesn't.
fn rank(from: Option<SfType>, to: SfType) -> Option<usize> {
    taken_for(from).iter().position(|f| *f == family(to))
}

/// Whether an argument of the type `from` is taken for a parameter of a table
/// function: there are no conversions, not even to another scale (recorded
/// 2026-12-26).
fn as_declared(from: Option<SfType>, to: SfType) -> bool {
    from.is_some_and(|from| same_type(from, to) && scale(from) == scale(to))
}

/// The digits of a type after the point.
fn scale(ty: SfType) -> Option<u8> {
    match ty {
        SfType::Number { scale, .. }
        | SfType::Time { scale }
        | SfType::TimestampNtz { scale }
        | SfType::TimestampLtz { scale }
        | SfType::TimestampTz { scale } => Some(scale),
        _ => None,
    }
}

/// Whether a body of the type `actual` can be one of a function that declares the
/// type `declared`. The scale of a time is part of its type here, that of a number
/// isn't.
fn same_type(actual: SfType, declared: SfType) -> bool {
    family(actual) == family(declared)
        && (matches!(actual, SfType::Number { .. }) || scale(actual) == scale(declared))
}

/// The type that an argument is cast to for a parameter of the type `to`, `None`
/// when it stays as it is. An argument of the parameter's own type keeps its
/// length and its precision, also where they are larger than the parameter's, and
/// a number keeps its digits after the point: `f(1.6)` for `f(a INT)` reads `1.6`
/// (recorded 2026-12-26).
///
/// # Errors
/// `001010` for a `TIME` as a timestamp.
fn cast(from: Option<SfType>, to: SfType) -> SfResult<Option<String>> {
    use Family::{Ltz, Ntz, Time, Tz};
    let same = from.is_some_and(|from| family(from) == family(to));
    match (from, to) {
        (
            Some(SfType::Number {
                precision: p,
                scale: s,
            }),
            SfType::Number { precision, scale },
        ) => {
            return Ok((s < scale).then(|| {
                let widened = p.saturating_add(scale - s).min(38);
                format!("NUMBER({},{scale})", precision.max(widened))
            }));
        }
        _ if same && !matches!(family(to), Time | Ntz | Ltz | Tz) => return Ok(None),
        (Some(from), _) if from == to => return Ok(None),
        (Some(from @ SfType::Time { .. }), _) if matches!(family(to), Ntz | Ltz | Tz) => {
            return Err(SfError::new(
                "001010",
                "42846",
                format!("SQL compilation error:\nincompatible types: [{from}] and [{to}]"),
            ));
        }
        _ => {}
    }
    Ok(Some(match to {
        SfType::Varchar { .. } => "VARCHAR".to_string(),
        SfType::Binary { .. } => "BINARY".to_string(),
        to => to.to_string(),
    }))
}

/// A parameter of an overload.
#[derive(Debug, Clone)]
struct Parameter {
    /// The name, which a call gives an argument.
    name: String,
    /// `Err` for a type that snowmock doesn't have.
    ty: SfResult<SfType>,
    default: Option<String>,
}

/// One of the functions of a name.
#[derive(Debug, Clone)]
struct Overload {
    key: ObjectKey,
    parameters: Vec<Parameter>,
    returns: String,
    language: String,
    body: Option<String>,
    /// Whether a version before this stored it, without the types of its parameters.
    is_old: bool,
    /// The columns of a table function, each with its type.
    table: Option<Vec<(String, String)>>,
    /// Whether the statement is the one that creates it.
    is_new: bool,
    /// Whether it gives NULL when an argument is.
    is_strict: bool,
}

impl Overload {
    fn of(object: &CatalogObject, is_new: bool) -> Self {
        let fact = |key: &str| object.properties.get(key).cloned();
        let returns = fact(routine::RETURNS).unwrap_or_default();
        let table = returns.starts_with("TABLE ").then(|| {
            let columns = fact(routine::COLUMNS).unwrap_or_default();
            let columns = routine::parameters(&columns).into_iter();
            columns.map(|c| (c.name, column_type(&c.ty))).collect()
        });
        let parameters = fact(routine::PARAMETERS).map(|text| routine::parameters(&text));
        Self {
            key: object.key.clone(),
            returns,
            table,
            // An external function or a data metric function has a text of its own.
            language: (object.subtype.clone())
                .or_else(|| fact(routine::LANGUAGE))
                .unwrap_or_else(|| "SQL".to_string()),
            body: fact(routine::BODY),
            is_old: parameters.is_none(),
            parameters: parameters
                .unwrap_or_default()
                .into_iter()
                .map(|p| Parameter {
                    ty: snowmock_sql::type_of(&p.ty),
                    name: p.name,
                    default: p.default,
                })
                .collect(),
            is_new,
            is_strict: object
                .properties
                .get(routine::NULL_CALL)
                .is_some_and(|v| v == "FALSE"),
        }
    }

    /// The type of what a call gives, as far as the declaration tells it.
    fn returned(&self) -> SfType {
        snowmock_sql::type_of(&self.returns).unwrap_or(SfType::TEXT)
    }

    fn required(&self) -> usize {
        self.parameters
            .iter()
            .filter(|p| p.default.is_none())
            .count()
    }

    /// The text of the body.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` for one that isn't SQL.
    fn body(&self) -> SfResult<&str> {
        if self.language != "SQL" {
            return Err(SfError::not_supported(format!(
                "a call of the function '{}', which isn't written in SQL ({})",
                self.key.name, self.language
            )));
        }
        let text = self.body.as_deref().unwrap_or_default();
        Ok(text)
    }

    /// Whether the body is a block.
    fn is_block(&self) -> bool {
        // `begin + 1` is an expression if a parameter has that name (recorded).
        let is_name = |p: &Parameter| ["BEGIN", "DECLARE"].contains(&p.name.as_str());
        self.language == "SQL"
            && self.body.as_deref().is_some_and(snowmock_sql::is_script)
            && !self.parameters.iter().any(is_name)
    }

    /// The body of one that is a block, in SQL: a call that the engine hands back to
    /// `scripting::function`. An argument is cast to the type of its parameter, but keeps
    /// the length of a text (recorded 2026-12-26).
    ///
    /// # Errors
    /// `SNOWMOCK-0001` for a parameter of a type that snowmock doesn't have.
    fn call_of_block(&self, exec: &CatalogExec<'_>) -> SfResult<String> {
        let types = self.parameters.iter().map(|p| match p.ty.clone()? {
            SfType::Varchar { .. } => Ok(SfType::TEXT),
            ty => Ok(ty),
        });
        let types = types.collect::<SfResult<Vec<SfType>>>()?;
        let returned = snowmock_sql::type_of(&self.returns).map_err(|_| {
            SfError::not_supported(format!(
                "a call of the function '{}', which returns the type {}",
                self.key.name, self.returns
            ))
        })?;
        let parameters: Vec<_> = self.names().into_iter().zip(&types).collect();
        let text = crate::scripting::function_text(
            exec,
            self.home(),
            self.body.as_deref().unwrap_or_default(),
            (&parameters, returned),
            self.is_strict,
        );
        // Wrong names fail the statement, also one without rows (recorded).
        crate::scripting::check_function(&text)?;
        let casts: Vec<_> = parameters
            .iter()
            .map(|(name, ty)| {
                let is_loose = matches!(ty, SfType::Variant | SfType::Object | SfType::Array);
                (name.clone(), (!is_loose).then(|| ty.to_string()))
            })
            .collect();
        let returns = column_type(&self.returns);
        Ok(snowmock_sql::function_of_block(
            &text,
            &returns,
            &casts,
            snowmock_sql::script::gives_new_values(self.body.as_deref().unwrap_or_default()),
        ))
    }

    /// The names of the parameters as the body has them.
    fn names(&self) -> Vec<String> {
        let names = self.parameters.iter().map(|p| p.name.to_uppercase());
        names.collect()
    }

    fn home(&self) -> [&str; 2] {
        [&self.key.database, &self.key.schema].map(|part| part.as_deref().unwrap_or_default())
    }
}

/// The type that a column of a table function is cast to. Text without a length can
/// have as much as Snowflake shows for it (recorded 2026-12-26).
fn column_type(written: &str) -> String {
    match snowmock_sql::type_of(written) {
        Ok(SfType::Varchar { .. }) if !written.contains('(') => "VARCHAR(134217728)".to_string(),
        Ok(ty) => ty.to_string(),
        Err(_) => written.to_string(),
    }
}

/// Where the parameters of an overload get their arguments from.
type Slots = Vec<Option<usize>>;

/// The overload of a call that was found, and the casts of its arguments.
#[derive(Clone, PartialEq)]
struct Picked {
    at: usize,
    casts: Vec<Option<String>>,
}

fn at_call(call: &FunctionCall, code: &str, state: &str, detail: &str) -> SfError {
    SfError::new(
        code,
        state,
        format!("SQL compilation error: {}\n{detail}", call.place()),
    )
}

/// `001044` for a call with arguments of these types.
fn invalid_types(call: &FunctionCall, types: &[Option<SfType>]) -> SfError {
    let types = types
        .iter()
        .map(|ty| ty.map_or_else(|| "NULL".to_string(), |ty| ty.to_string()));
    let name = call.written();
    at_call(
        call,
        "001044",
        "42P13",
        &format!(
            "Invalid argument types for function '{}': ({})",
            name.last(),
            types.collect::<Vec<_>>().join(", ")
        ),
    )
}

/// The overloads that take the arguments of `call` by their number and names, by
/// their place in `overloads`. None when only the types can tell what is wrong.
///
/// # Errors
/// `000953` for an argument without a name after one with, `000942` for a name
/// given twice, `000944` when no overload has the names, `000939` for too many
/// arguments, `001044` for none where one is needed.
#[allow(clippy::too_many_lines)] // one step after the other
fn fitting(call: &FunctionCall, overloads: &[Overload]) -> SfResult<Vec<(usize, Slots)>> {
    let written = call.written();
    let function = written.last();
    if !call.is_simple() {
        return Err(SfError::not_supported(format!(
            "a call of the function '{function}' with DISTINCT, FILTER or a wildcard"
        )));
    }
    if overloads.iter().any(|o| o.is_old) {
        return Err(SfError::not_supported(format!(
            "a call of the function '{function}', which an older version of snowmock stored: create it again"
        )));
    }
    let names = call.argument_names();
    if let Some(signature) = call.signature() {
        let mut all = overloads.iter();
        let at = all
            .position(|o| o.key.signature == signature)
            .ok_or_else(|| SfError::internal("a call of an overload that is gone"))?;
        return Ok(vec![(at, (0..names.len()).map(Some).collect())]);
    }
    let mut given: Vec<&str> = names.iter().copied().flatten().collect();
    let positional = names.iter().take_while(|name| name.is_none()).count();
    if call.is_table() && positional > 0 && !given.is_empty() {
        return Err(at_call(
            call,
            "000943",
            "42601",
            &format!("illegal mixing of named and positional arguments for function {function}"),
        ));
    }
    if names.iter().skip(positional).any(Option::is_none) {
        return Err(at_call(
            call,
            "000953",
            "42601",
            &format!(
                "positional argument cannot follow named argument in function call '{function}'"
            ),
        ));
    }
    if let Some((_, twice)) = given
        .iter()
        .enumerate()
        .find(|(i, n)| given[..*i].contains(n))
    {
        return Err(at_call(
            call,
            "000942",
            "42601",
            &format!("duplicate named argument {twice} for function {function}"),
        ));
    }
    let slots = |overload: &Overload| -> Option<Slots> {
        let known = |name: &&str| {
            let mut later = overload.parameters.iter().skip(positional);
            later.any(|p| p.name == **name)
        };
        if names.len() > overload.parameters.len() || !given.iter().all(known) {
            return None;
        }
        let all = overload.parameters.iter().enumerate().map(|(i, p)| {
            let at = if i < positional {
                Some(i)
            } else {
                names.iter().position(|name| *name == Some(p.name.as_str()))
            };
            (at.is_some() || p.default.is_some()).then_some(at)
        });
        all.collect()
    };
    let fits = overloads.iter().enumerate();
    let fits: Vec<_> = fits.filter_map(|(at, o)| Some((at, slots(o)?))).collect();
    if !fits.is_empty() {
        return Ok(fits);
    }
    if !given.is_empty() {
        given.sort_unstable();
        return Err(at_call(
            call,
            "000944",
            "42601",
            &format!(
                "named arguments [{}] do not match any signature for function {function}",
                given.join(", ")
            ),
        ));
    }
    let most = overloads.iter().map(|o| o.parameters.len()).max();
    let most = most.unwrap_or_default();
    // Those of a table function fail for their types.
    if names.len() > most && !call.is_table() {
        return Err(at_call(
            call,
            "000939",
            "22023",
            &format!(
                "too many arguments for function [{function}({})] expected {most}, got {}",
                call.argument_texts(),
                names.len()
            ),
        ));
    }
    if names.is_empty() {
        return Err(invalid_types(call, &[]));
    }
    Ok(fits)
}

/// The one of the overloads in `fits` that `call` means, whose arguments have
/// these types.
///
/// # Errors
/// `001044` when none takes them; `SNOWMOCK-0001` when each of two overloads takes
/// another argument better: Snowflake then compares costs that aren't known.
fn pick(
    call: &FunctionCall,
    types: &[Option<SfType>],
    fits: &[(usize, Slots)],
    overloads: &[Overload],
) -> SfResult<Picked> {
    let mut ranked = Vec::new();
    for (at, slots) in fits {
        let mut ranks = vec![0; types.len()];
        let mut casts = Vec::new();
        let mut takes = true;
        for (slot, parameter) in slots.iter().zip(&overloads[*at].parameters) {
            let Some(argument) = *slot else { continue };
            let to = parameter.ty.clone()?;
            let from = types.get(argument).copied().flatten();
            let rank = if call.is_table() {
                as_declared(from, to).then_some(0)
            } else {
                rank(from, to)
            };
            match rank {
                Some(rank) => ranks[argument] = rank,
                None => takes = false,
            }
            casts.push((from, to));
        }
        if takes {
            ranked.push((*at, ranks, casts));
        }
    }
    let better = |a: &[usize], b: &[usize]| a.iter().zip(b).all(|(a, b)| a <= b);
    let best = ranked.iter().find(|(at, ranks, _)| {
        let mut others = ranked.iter().filter(|(other, _, _)| other != at);
        others.all(|(_, other, _)| better(ranks, other) && ranks != other)
    });
    match best {
        Some((at, _, casts)) => Ok(Picked {
            at: *at,
            casts: casts
                .iter()
                .map(|(from, to)| cast(*from, *to))
                .collect::<SfResult<_>>()?,
        }),
        None if ranked.is_empty() => Err(invalid_types(call, types)),
        None => Err(SfError::not_supported(format!(
            "a call of the function '{}' that more than one overload takes: cast the arguments to the \
             types of the one that is meant",
            call.written()
        ))),
    }
}

/// A procedure that a `CALL` means.
pub(crate) struct Procedure {
    pub name: String,
    /// The database and schema that it is in.
    pub home: [String; 2],
    pub parameters: Vec<ProcedureParameter>,
    pub returns: SfType,
    /// The columns of one that returns a table, each with its type.
    pub table: Option<Vec<(String, SfType)>>,
    pub body: String,
    /// Whether it runs with the rights of its owner, and in its own schema.
    pub is_owners: bool,
    /// Whether it isn't called with a NULL.
    pub is_strict: bool,
}

/// A parameter of a [`Procedure`], with what a call gives it.
pub(crate) struct ProcedureParameter {
    pub name: String,
    pub ty: SfType,
    /// Which argument of the call.
    pub argument: Option<usize>,
    /// The expression for its value if there is none.
    pub default: Option<String>,
}

/// The procedures with this full name.
pub(crate) fn procedures(store: &dyn MetadataStore, full: &Full) -> SfResult<Vec<CatalogObject>> {
    let [database, schema, name] = full;
    let mut all = store.objects("PROCEDURE", Some(database), Some(schema))?;
    all.retain(|o| o.key.name == *name);
    Ok(all)
}

/// The procedure among `objects`, which all have its name, `written` or `full`, that takes
/// arguments of these names and types. A type is `None` for a NULL without one.
///
/// # Errors
/// `002139` when there is none, `002141` for a name with its schema; those of
/// [`fitting`] and [`pick`]; `000943` for arguments with and without names;
/// `SNOWMOCK-0001` for one that isn't in SQL.
pub(crate) fn procedure_among(
    (objects, takes_defaults): (&[CatalogObject], bool),
    (written, full): (&ObjName, &Full),
    names: &[Option<String>],
    types: &[Option<SfType>],
) -> SfResult<Procedure> {
    if objects.is_empty() {
        // A name with its schema is told apart from one without (recorded).
        let (code, sqlstate, what) = if written.0.len() > 1 {
            ("002141", "42601", "user-defined function")
        } else {
            ("002139", "02000", "function")
        };
        return Err(SfError::new(
            code,
            sqlstate,
            format!("SQL compilation error:\nUnknown {what} {written}."),
        ));
    }
    let mut overloads: Vec<Overload> = objects.iter().map(|o| Overload::of(o, false)).collect();
    if !takes_defaults {
        let parameters = overloads.iter_mut().flat_map(|o| &mut o.parameters);
        parameters.for_each(|parameter| parameter.default = None);
    }
    let call = FunctionCall::of_procedure(written, names)?;
    if names.iter().any(Option::is_some) && names.iter().any(Option::is_none) {
        let name = written.last();
        let detail =
            format!("illegal mixing of named and positional arguments for function {name}");
        return Err(at_call(&call, "000943", "42601", &detail));
    }
    let fits = fitting(&call, &overloads)?;
    let picked = pick(&call, types, &fits, &overloads)?;
    let (object, overload) = (&objects[picked.at], &overloads[picked.at]);
    let slots = fits.into_iter().find(|(at, _)| *at == picked.at);
    let (_, slots) = slots.ok_or_else(|| SfError::internal("a call without its overload"))?;
    if overload.language != "SQL" {
        return Err(SfError::not_supported(format!(
            "a call of the procedure '{}', which isn't written in SQL ({})",
            overload.key.name, overload.language
        )));
    }
    let parameters = overload.parameters.iter().zip(slots);
    let table = overload.table.as_ref().map(|columns| {
        let columns = columns.iter();
        columns
            .map(|(name, ty)| Ok((name.clone(), snowmock_sql::type_of(ty)?)))
            .collect::<SfResult<_>>()
    });
    let unsupported = |what: &str| {
        Err(SfError::not_supported(format!(
            "a call of the procedure '{}', {what}",
            overload.key.name
        )))
    };
    if object
        .properties
        .get(routine::EXECUTE_AS)
        .is_some_and(|v| v == "RESTRICTED CALLER")
    {
        return unsupported("which runs with restricted rights of its caller");
    }
    let returns = match snowmock_sql::type_of(&overload.returns) {
        _ if overload.table.is_some() => SfType::TEXT,
        Ok(ty) => ty,
        Err(_) => return unsupported(&format!("which returns the type {}", overload.returns)),
    };
    let is = |key: &str, value: &str| object.properties.get(key).is_some_and(|v| v == value);
    Ok(Procedure {
        name: overload.key.name.clone(),
        home: [full[0].clone(), full[1].clone()],
        parameters: parameters
            .map(|(parameter, argument)| {
                Ok(ProcedureParameter {
                    name: parameter.name.clone(),
                    ty: parameter.ty.clone()?,
                    argument,
                    default: parameter.default.clone(),
                })
            })
            .collect::<SfResult<_>>()?,
        returns,
        table: table.transpose()?,
        body: overload.body.clone().unwrap_or_default(),
        is_owners: !is(routine::EXECUTE_AS, "CALLER"),
        is_strict: is(routine::NULL_CALL, "FALSE"),
    })
}

/// `001044` for a procedure that a `FROM` calls and that returns a value.
pub(crate) fn no_table(name: &str, types: &[Option<SfType>]) -> SfError {
    let types = types
        .iter()
        .map(|ty| ty.map_or_else(|| "NULL".to_string(), |ty| ty.to_string()));
    let detail = format!(
        "SQL compilation error:\nInvalid argument types for function '{name}': ({})",
        types.collect::<Vec<_>>().join(", ")
    );
    SfError::new("001044", "42P13", detail)
}

/// Whether two types are of one family, as a procedure's returned columns have to be.
pub(crate) fn are_alike(a: SfType, b: SfType) -> bool {
    family(a) == family(b)
}

/// Reads `text`, the body of `overload` or a default of one of its parameters. Its
/// names are those of the function's own schema, and views are put in.
fn read_body(
    store: &dyn MetadataStore,
    variables: &Variables,
    overload: &Overload,
    text: &str,
    names: &[String],
    depth: usize,
) -> SfResult<FunctionBody> {
    // `IDENTIFIER('t')` is a name before the body is anything else.
    let replaced =
        crate::stage_exec::named(text, &BTreeMap::new(), variables).map_err(|e| {
            match e.code.as_str() {
                "001003" | "002049" => {
                    SfError::not_supported("IDENTIFIER in a function of something else than a name")
                }
                _ => e,
            }
        })?;
    let text = replaced.as_ref().map_or(text, |(sql, _)| sql.as_str());
    let mut body = function_body(text, names, overload.table.is_some())?;
    let query = body
        .query
        .with_variables(&|reference, at| match reference {
            VariableRef::GetComputed(_) => Err(SfError::not_supported(
                "GETVARIABLE of a computed name in a function",
            )),
            other => crate::variables::reference(variables, other, at),
        })?;
    let full = |written: &ObjName| Some(within(overload.home(), written));
    let query = query.with_function_names(&full, depth);
    let mut views = Views {
        store,
        target: None,
        count: 0,
        variables,
        depth,
        starred: Vec::new(),
    };
    let query = views.expand(&query, &full, &mut Vec::new())?;
    body.query = at_home(store, query, overload.home(), false)?;
    Ok(body)
}

/// The columns of the table with this full name, for a body that reads it.
fn columns_of(store: &dyn MetadataStore, full: &[String]) -> Option<Vec<String>> {
    if let [marker, database, schema, function] = full
        && marker == snowmock_sql::TABLE_FUNCTION
    {
        let stored = store
            .objects("FUNCTION", Some(database), Some(schema))
            .ok()?;
        let mut all = stored
            .iter()
            .filter(|o| o.key.name == *function)
            .filter_map(|o| Overload::of(o, false).table)
            .map(|columns| columns.into_iter().map(|(name, _)| name).collect());
        let first = all.next()?;
        // Overloads can have other columns.
        return all
            .all(|other: Vec<String>| other == first)
            .then_some(first);
    }
    let [database, schema, table] = full else {
        return None;
    };
    let Some(table) = store.table(database, schema, table).ok()? else {
        return crate::streams::columns(store, &[database, schema, table].map(Clone::clone));
    };
    Some(table.columns.into_iter().map(|c| c.name).collect())
}

/// `090206` for a function whose body calls it, also through others.
fn cycle(name: &str) -> SfError {
    SfError::new(
        "090206",
        "42601",
        format!("Detected a cycle in SQL UDF: {name}"),
    )
}

/// The functions of each name that a statement calls.
struct Known<'a> {
    store: &'a dyn MetadataStore,
    /// The function that the statement creates, which isn't stored yet.
    creates: Option<&'a CatalogObject>,
    found: BTreeMap<(Full, bool), Vec<Overload>>,
}

impl Known<'_> {
    /// The scalar functions of a name, or the table functions of it.
    fn overloads(&mut self, full: &Full, is_table: bool) -> SfResult<&[Overload]> {
        let key = (full.clone(), is_table);
        if !self.found.contains_key(&key) {
            let [database, schema, name] = full;
            let named = |key: &ObjectKey| key.name == *name;
            let creates = self.creates.filter(|o| {
                named(&o.key)
                    && o.key.database.as_ref() == Some(database)
                    && o.key.schema.as_ref() == Some(schema)
            });
            let stored = self
                .store
                .objects("FUNCTION", Some(database), Some(schema))?;
            let overloads = stored
                .iter()
                .filter(|o| named(&o.key) && creates.is_none_or(|new| new.key != o.key))
                .map(|o| Overload::of(o, false))
                .chain(creates.map(|o| Overload::of(o, true)))
                .filter(|o| o.table.is_some() == is_table);
            self.found.insert(key.clone(), overloads.collect());
        }
        Ok(self.found.get(&key).map_or(&[], Vec::as_slice))
    }
}

/// `002142` or `002143` for the table function that `call` names. None for one of
/// Snowflake's own schemas, which are more than snowmock knows.
fn unknown_table_function(call: &FunctionCall) -> Option<SfError> {
    let name = call.written();
    let error = |code: &str, kind: &str| {
        SfError::new(
            code,
            "42601",
            format!("SQL compilation error:\nUnknown {kind} {name}"),
        )
    };
    match name.0.as_slice() {
        [_] => Some(error("002142", "table function")),
        [schema, _] | [_, schema, _] if schema == "INFORMATION_SCHEMA" => None,
        [database, _, _] if database == "SNOWFLAKE" => None,
        _ => Some(error("002143", "user-defined table function")),
    }
}

impl CatalogExec<'_> {
    /// `query` with each `$n` made the column that it names, where an argument of
    /// a function has one; `None` where none does. In the body of the function,
    /// which takes the argument's place, it would name a column of the body's
    /// tables (#1476).
    ///
    /// # Errors
    /// `000904` for a place that no source has, `002028` for one that several have.
    pub(crate) fn with_argument_places(
        &self,
        query: &SqlQuery,
        depth: usize,
        action: &str,
        target: Option<&TableInput>,
    ) -> SfResult<Option<Expanded>> {
        // Before the other thread, which can't reach the session.
        let made_up =
            |name: &ObjName| matches!(name.0.as_slice(), [one] if one == snowmock_sql::TARGET);
        let names: Vec<(ObjName, ObjName)> = Self::catalog_tables(query)
            .filter(|name| !made_up(name))
            .filter_map(|name| {
                let (d, s, t) = self.resolve_table(&name, action).ok()?;
                Some((name, ObjName(vec![d, s, t])))
            })
            .collect();
        let resolve = |name: &ObjName| {
            let full = names.iter().find(|(written, _)| written == name);
            full.map_or_else(|| name.clone(), |(_, full)| full.clone())
        };
        let store = self.store;
        let versions: Vec<([String; 3], Vec<String>)> = (self.versions.borrow().iter())
            .map(|old| {
                let columns = old.input.columns.iter().map(|c| c.name.clone());
                (old.input.name.clone(), columns.collect())
            })
            .collect();
        // What a data change calls the table that it changes has its columns.
        let changed: Option<Vec<String>> = target.map(|t| {
            let columns = t.columns.iter().map(|c| c.name.clone());
            columns.collect()
        });
        let columns = |full: &[String]| match full {
            [one] if one == snowmock_sql::TARGET => changed.clone(),
            _ => match versions.iter().find(|(name, _)| name == full) {
                Some((_, columns)) => Some(columns.clone()),
                None => columns_of(store, full),
            },
        };
        on_stack(depth, || {
            let placed = query.with_argument_places(&resolve, &columns)?;
            Ok::<_, SfError>(placed.map(|query| Expanded::new(query, depth)))
        })?
    }

    /// `query` with the body of the function in place of each call of a function
    /// written in SQL, and every table of a body with its full name; `None` when
    /// it calls none. Views were put in before. `depth` is the stack that the
    /// trees of `query` need. A call of a function that doesn't exist stays, and
    /// fails in the engine.
    ///
    /// # Errors
    /// Those of a call that no overload takes; those of the body; `SNOWMOCK-0001`
    /// for a function in another language and for what snowmock can't tell.
    pub(crate) fn with_functions(
        &self,
        query: &SqlQuery,
        depth: usize,
        action: &str,
        target: Option<&TableInput>,
    ) -> SfResult<Option<Expanded>> {
        self.with_new_function(query, depth, (action, target), None)
    }

    #[allow(clippy::too_many_lines)] // one step after the other
    fn with_new_function(
        &self,
        query: &SqlQuery,
        depth: usize,
        (action, target): (&str, Option<&TableInput>),
        creates: Option<&CatalogObject>,
    ) -> SfResult<Option<Expanded>> {
        let calls = on_stack(depth, || query.function_calls())?;
        let mut names: Vec<(ObjName, Full)> = Vec::new();
        let mut all: Vec<(&FunctionCall, Option<Full>)> = Vec::new();
        for call in &calls {
            if let Some(full) = call.full() {
                all.push((call, Some(full.clone())));
                continue;
            }
            let written = call.written();
            // Without a schema there is no such function.
            let full = self.resolve_table(&written, action).ok();
            let full = full.map(|(d, s, f)| [d, s, f]);
            if let Some(full) = &full {
                names.push((written, full.clone()));
            }
            all.push((call, full));
        }
        let mut known = Known {
            store: self.store,
            creates,
            found: BTreeMap::new(),
        };
        let mut any = false;
        for (call, full) in all {
            let found = match &full {
                Some(full) => !known.overloads(full, call.is_table())?.is_empty(),
                None => false,
            };
            if call.is_table()
                && !found
                && let Some(error) = unknown_table_function(call)
            {
                return Err(error);
            }
            any |= found;
        }
        if !any {
            return Ok(None);
        }
        drop(calls);
        let resolved = on_stack(depth.max(stack::ORDINARY), || {
            query.with_function_names(
                &|written| {
                    let mut names = names.iter();
                    names
                        .find(|(name, _)| name == written)
                        .map(|(_, full)| full.clone())
                },
                0,
            )
        })?;
        let mut current = Expanded::new(resolved, stack::STATEMENT);
        let (mut seen, mut left) = (0, LARGEST);
        let mut numbers: Vec<FunctionCall> = Vec::new();
        loop {
            let query = current
                .query()
                .ok_or_else(|| SfError::internal("a query that is gone"))?;
            let mut calls = Vec::new();
            let query = on_stack(stack::STATEMENT, || query.with_units())?;
            let numbered = Expanded::new(query, stack::STATEMENT);
            let query = numbered
                .query()
                .ok_or_else(|| SfError::internal("a query that is gone"))?;
            for call in on_stack(stack::STATEMENT, || query.function_calls())? {
                let overloads = match call.full() {
                    Some(full) => known.overloads(full, call.is_table())?,
                    None => &[],
                };
                if call.is_table()
                    && overloads.is_empty()
                    && let Some(error) = unknown_table_function(&call)
                {
                    return Err(error);
                }
                if !overloads.is_empty() {
                    let overloads = overloads.to_vec();
                    calls.push((call, overloads));
                }
            }
            if calls.is_empty() {
                return Ok(Some(current));
            }
            if seen + calls.len() > MOST {
                return Err(SfError::not_supported(format!(
                    "a statement with more than {MOST} calls of functions, with those in their bodies"
                )));
            }
            if let Some((call, _)) = calls.iter().find(|(call, _)| call.depth() > DEEPEST) {
                return Err(SfError::not_supported(format!(
                    "a call of the function '{}' inside {DEEPEST} others",
                    call.written()
                )));
            }
            let values = self.call_values(query, &calls, &mut numbers, (action, target))?;
            // The others only got their defaults.
            seen += values
                .iter()
                .filter(|(c, _)| c.signature().is_some())
                .count();
            let next = on_stack(stack::STATEMENT, || {
                query.with_call_values(&values, &mut left)
            })??;
            current = Expanded::new(next, stack::STATEMENT);
        }
    }

    /// What takes the place of some of `calls`, at least one. `numbers` has the calls
    /// whose bodies were put in: the place of a call tells its body from others, and
    /// the same call has the same body.
    ///
    /// Only the calls of the first part of the statement get one that depends on
    /// types: in the others, a column can be what a call computes, whose type isn't
    /// known before its body is there.
    #[allow(clippy::too_many_lines)] // one step after the other
    fn call_values(
        &self,
        query: &SqlQuery,
        calls: &[(FunctionCall, Vec<Overload>)],
        numbers: &mut Vec<FunctionCall>,
        (action, target): (&str, Option<&TableInput>),
    ) -> SfResult<Vec<(FunctionCall, CallValue)>> {
        let mut number_of = |call: &FunctionCall| {
            let known = numbers.iter().position(|other| other.is_like(call));
            known.unwrap_or_else(|| {
                numbers.push(call.clone());
                numbers.len() - 1
            })
        };
        let first = calls.iter().filter(|(call, _)| call.is_ready());
        let first = first.map(|(call, _)| call.unit()).min();
        let mut fits = Vec::with_capacity(calls.len());
        let mut values = Vec::new();
        for (call, overloads) in calls {
            let found = fitting(call, overloads)?;
            if let ([(at, slots)], true) = (found.as_slice(), call.is_ready()) {
                let overload = &overloads[*at];
                // An error names the types of the arguments that are written, so
                // they are looked at before a default joins them.
                let is_written =
                    slots.iter().all(Option::is_some) || slots.iter().all(Option::is_none);
                if call.signature().is_none() && is_written {
                    values.push((call.clone(), self.filled(call, overload, slots)?));
                } else if call.signature().is_some() && overload.parameters.is_empty() {
                    let value = self.expanded(call, overload, &[], number_of(call))?;
                    values.push((call.clone(), value));
                }
            }
            fits.push(found);
        }
        if !values.is_empty() {
            return Ok(values);
        }
        let probes: Vec<_> = calls
            .iter()
            .enumerate()
            .zip(&fits)
            .map(|((number, (call, overloads)), fits)| {
                let at = fits.first().map_or(0, |(at, _)| *at);
                let value = match &overloads[at].table {
                    Some(columns) => call.table_probe(number, columns)?,
                    None => call.probe(number),
                };
                Ok((call.clone(), value))
            })
            .collect::<SfResult<_>>()?;
        let returns: Vec<SfType> = calls
            .iter()
            .zip(&fits)
            .map(|((_, overloads), fits)| {
                let at = fits.first().map_or(0, |(at, _)| *at);
                overloads[at].returned()
            })
            .collect();
        let asked = on_stack(stack::STATEMENT, || {
            // Each takes the place of as much.
            let mut unlimited = usize::MAX;
            query.with_call_values(&probes, &mut unlimited)
        })??;
        let asked = Expanded::new(asked, stack::STATEMENT);
        let asked = asked
            .query()
            .ok_or_else(|| SfError::internal("a query that is gone"))?;
        let (sql, mut tables) = self.prepare(asked, action, target)?;
        // The rows that an `INSERT ALL` holds are no table of the catalog.
        let held = target.filter(|t| t.name[2] == snowmock_sql::SOURCE_ROWS);
        tables.extend(held.cloned());
        let planning = self.planning(stack_for(&sql, &tables));
        let time = self.statement_time();
        let (types, failed) = self
            .engine
            .argument_types(&sql, tables, time, &returns, planning)?;
        for (number, ((call, overloads), fits)) in calls.iter().zip(&fits).enumerate() {
            let Some(lists) = types
                .get(&number)
                .filter(|_| call.is_ready() && Some(call.unit()) == first)
            else {
                continue;
            };
            if fits.is_empty() {
                return Err(invalid_types(
                    call,
                    lists.first().map_or(&[], Vec::as_slice),
                ));
            }
            let mut picked: Vec<Picked> = Vec::new();
            for types in lists {
                let one = pick(call, types, fits, overloads)?;
                if !picked.contains(&one) {
                    picked.push(one);
                }
            }
            let [one] = picked.as_slice() else {
                return Err(SfError::not_supported(format!(
                    "the same call of the function '{}' with arguments of other types in one statement",
                    call.written()
                )));
            };
            let overload = &overloads[one.at];
            let value = if call.signature().is_none() {
                let mut fits = fits.iter();
                let slots = fits.find(|(at, _)| *at == one.at).map(|(_, slots)| slots);
                self.filled(call, overload, slots.map_or(&[], Vec::as_slice))?
            } else {
                self.expanded(call, overload, &one.casts, number_of(call))?
            };
            values.push((call.clone(), value));
        }
        if values.is_empty() {
            return Err(failed.unwrap_or_else(|| {
                SfError::not_supported("a call of a function in such a place")
            }));
        }
        Ok(values)
    }

    /// `call` with an argument for every parameter of `overload`.
    fn filled(
        &self,
        call: &FunctionCall,
        overload: &Overload,
        slots: &[Option<usize>],
    ) -> SfResult<CallValue> {
        let (store, variables) = (self.store, self.variables);
        let depth = call.depth() + 1;
        on_stack(stack::STATEMENT, move || {
            let mut defaults = Vec::new();
            for (slot, parameter) in slots.iter().zip(&overload.parameters) {
                defaults.push(match (slot, &parameter.default) {
                    (None, Some(text)) => {
                        Some(read_body(store, variables, overload, text, &[], depth)?)
                    }
                    _ => None,
                });
            }
            let all = slots.iter().zip(&defaults);
            let all: Vec<Filling<'_>> = all
                .filter_map(|(slot, default)| match (slot, default) {
                    (Some(at), _) => Some(Filling::Given(*at)),
                    (None, Some(default)) => Some(Filling::Default(default)),
                    (None, None) => None,
                })
                .collect();
            call.filled(&overload.key.signature, &all)
        })?
    }

    /// The body of `overload` with the arguments of `call`.
    fn expanded(
        &self,
        call: &FunctionCall,
        overload: &Overload,
        casts: &[Option<String>],
        number: usize,
    ) -> SfResult<CallValue> {
        if overload.is_new && call.depth() > 0 {
            return Err(cycle(&overload.key.name));
        }
        let mut text = overload.body()?;
        let call_of_block;
        if overload.is_block() {
            if call.depth() > 0 {
                return Err(SfError::new(
                    "000002",
                    "0A000",
                    "Unsupported feature 'Snowflake Scripting UDF'.",
                ));
            }
            call_of_block = overload.call_of_block(self)?;
            text = &call_of_block;
        }
        if is_large(text) {
            self.take_turn()?;
        }
        let (store, variables) = (self.store, self.variables);
        let depth = call.depth() + 1;
        on_stack(stack::STATEMENT, move || {
            let body = read_body(store, variables, overload, text, &overload.names(), depth)?;
            let tables = |full: &[String]| columns_of(store, full);
            let body = body.with_places(&tables)?;
            match &overload.table {
                // Its own types are wanted, to compare them with the declared ones.
                Some(_) if overload.is_new => call.expanded_table(&body, None, &tables, number),
                Some(columns) => call.expanded_table(&body, Some(columns), &tables, number),
                None => call.expanded(&body, casts, &tables, number),
            }
        })?
    }
}

/// Whether some number of arguments is taken by both functions, with the same
/// types. Snowflake then doesn't create the second (recorded 2026-12-26).
fn clash(a: &Overload, b: &Overload) -> bool {
    let types = |o: &Overload| -> Vec<Option<Family>> {
        let types = o.parameters.iter().map(|p| p.ty.as_ref().ok());
        types.map(|ty| ty.copied().map(family)).collect()
    };
    let (of_a, of_b) = (types(a), types(b));
    let least = a.required().max(b.required());
    let most = of_a.len().min(of_b.len());
    least <= most
        && of_a[..least]
            .iter()
            .zip(&of_b[..least])
            .all(|(a, b)| a.is_some() && a == b)
}

impl CatalogExec<'_> {
    /// Fails a `CREATE FUNCTION` that Snowflake doesn't take. The body of one that
    /// is written in SQL is planned. What only snowmock can't do in it fails when
    /// the function is called.
    ///
    /// # Errors
    /// `000946` for a parameter without a default after one with, `000947` for a
    /// default that is a query, `000949` for an overload that some call could mean
    /// as well as another, `090200` for a name that two parameters have, `090203`
    /// for a body that isn't SQL, `090206` for one that calls itself, `090207` for
    /// one that gives another type; what the body fails with.
    pub(crate) fn check_function(&self, new: &CatalogObject, mode: CreateMode) -> SfResult<()> {
        if mode == CreateMode::IfNotExists && self.store.object(&new.key)?.is_some() {
            return Ok(());
        }
        let overload = Overload::of(new, true);
        let wrong = |code: &str, detail: String| {
            Err(SfError::new(
                code,
                "42601",
                format!("SQL compilation error: error line 0 at position 0\n{detail}"),
            ))
        };
        let mut optional: Option<&str> = None;
        for parameter in &overload.parameters {
            match (&parameter.default, optional) {
                (None, Some(before)) => {
                    return wrong(
                        "000946",
                        format!(
                            "required argument {} cannot follow optional argument {before}",
                            parameter.name
                        ),
                    );
                }
                (Some(_), None) => optional = Some(&parameter.name),
                _ => {}
            }
        }
        let mut known = Known {
            store: self.store,
            creates: None,
            found: BTreeMap::new(),
        };
        if let (Some(database), Some(schema)) = (&new.key.database, &new.key.schema) {
            let full = [database.clone(), schema.clone(), new.key.name.clone()];
            let mut others = known.overloads(&full, overload.table.is_some())?.iter();
            if others.any(|other| !other.is_old && other.key != new.key && clash(&overload, other))
            {
                return Err(SfError::new(
                    "000949",
                    "42723",
                    format!(
                        "SQL compilation error: Cannot overload FUNCTION '{}' as it would cause \
                         ambiguous FUNCTION overloading.",
                        new.key.name
                    ),
                ));
            }
        }
        if overload.language != "SQL" {
            return Ok(());
        }
        let names = overload.names();
        if let Some((_, twice)) = names
            .iter()
            .enumerate()
            .find(|(i, n)| names[..*i].contains(n))
        {
            return Err(SfError::new(
                "090200",
                "42601",
                format!("Argument '{twice}' repeats in the function signature."),
            ));
        }
        if let Some(columns) = &overload.table {
            let names = || columns.iter().map(|(name, _)| name);
            if let Some((_, twice)) = names()
                .enumerate()
                .find(|(i, name)| names().take(*i).any(|before| before == *name))
            {
                return Err(SfError::new(
                    "090211",
                    "42601",
                    format!("Return signature contains a duplicate column name '{twice}'."),
                ));
            }
        }
        self.check_body(new, &overload)
    }

    fn check_body(&self, new: &CatalogObject, overload: &Overload) -> SfResult<()> {
        let Ok(text) = overload.body() else {
            return Ok(());
        };
        if overload.is_block() {
            return check_block(overload, text);
        }
        // A `$n` is a column by its place, and the body is checked like any
        // other (#743). A text that only quotes one is taken as before.
        let mut pairs = text.as_bytes().windows(2);
        let quotes_one = pairs.any(|two| two[0] == b'$' && two[1].is_ascii_digit());
        if quotes_one && !snowmock_sql::writes_a_place(text) {
            return Ok(());
        }
        let (store, variables) = (self.store, self.variables);
        let read = on_stack(
            stack::STATEMENT,
            || -> SfResult<(bool, Option<usize>, Vec<bool>)> {
                for parameter in &overload.parameters {
                    if let Some(text) = &parameter.default {
                        let default = read_body(store, variables, overload, text, &[], 1)?;
                        default.check_names()?;
                        if default.reads() {
                            return Err(SfError::new(
                                "000947",
                                "42601",
                                format!(
                                    "SQL compilation error: error line 0 at position 0\n\
                                 invalid default argument expression {text}"
                                ),
                            ));
                        }
                    }
                }
                let body = read_body(store, variables, overload, text, &overload.names(), 1)?;
                if overload.table.is_some() && !body.is_query() {
                    return Err(SfError::new(
                        "090209",
                        "42601",
                        format!("Table function definition expected a subquery, found '{text}'."),
                    ));
                }
                Ok((body.is_null(), body.columns(), body.null_columns()))
            },
        )?;
        let (is_null, columns, nulls) = match read {
            Ok(read) => read,
            Err(error) => return self.known_failure(error, overload),
        };
        let returns = &overload.returns;
        let mismatch = |actual: &str| {
            Err(SfError::new(
                "090207",
                "42601",
                format!(
                    "Declared return type '{returns}' is incompatible with actual return type \
                     '{actual}'"
                ),
            ))
        };
        if overload.table.is_none() && columns.is_some_and(|n| n != 1) {
            return mismatch("ROW");
        }
        let types: SfResult<Vec<SfType>> =
            overload.parameters.iter().map(|p| p.ty.clone()).collect();
        let Ok(types) = types else {
            return Ok(());
        };
        let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
        let name = [
            overload.home()[0],
            overload.home()[1],
            overload.key.name.as_str(),
        ]
        .map(quoted);
        let args = types.iter().map(|ty| format!("CAST(NULL AS {ty})"));
        let call = format!(
            "{}({})",
            name.join("."),
            args.collect::<Vec<_>>().join(", ")
        );
        if let Some(columns) = &overload.table {
            let planned = self.types_of(&format!("SELECT * FROM TABLE({call})"), new);
            return match planned {
                Ok(actual) => check_columns(columns, &actual, &nulls),
                Err(error) => self.known_failure(error, overload),
            };
        }
        let Ok(declared) = snowmock_sql::type_of(returns) else {
            return Ok(());
        };
        let actual = match self.types_of(&format!("SELECT {call}"), new) {
            Ok(actual) => actual.first().copied().unwrap_or(declared),
            Err(error) => return self.known_failure(error, overload),
        };
        if is_null || same_type(actual, declared) {
            return Ok(());
        }
        mismatch(&shown(actual))
    }

    /// The types of the columns of `sql`, which calls the function `new`.
    fn types_of(&self, sql: &str, new: &CatalogObject) -> SfResult<Vec<SfType>> {
        let snowmock_sql::Compiled::Query(query) = snowmock_sql::compile(sql)? else {
            return Err(SfError::internal("a call that is no query"));
        };
        let called = self.with_new_function(&query, 0, ("SELECT", None), Some(new))?;
        let query = called.as_ref().and_then(Expanded::query).unwrap_or(&query);
        let (sql, tables) = self.prepare(query, "SELECT", None)?;
        let planning = self.planning(stack_for(&sql, &tables));
        let time = self.statement_time();
        let columns = self.engine.describe_as(&sql, tables, time, planning)?;
        Ok(columns.into_iter().map(|c| c.ty).collect())
    }
}

/// Fails for a function whose body is a block that Snowflake doesn't take.
///
/// # Errors
/// `602001` for a type that such a function can't return, `090203` for wrong syntax, and
/// `602000` or `602003` for what the block of a function can't have.
fn check_block(overload: &Overload, text: &str) -> SfResult<()> {
    let ty = match snowmock_sql::type_of(&overload.returns) {
        _ if overload.table.is_some() => Some("TABLE return type"),
        Ok(SfType::Variant) => Some("VARIANT"),
        Ok(SfType::Array) => Some("ARRAY"),
        Ok(SfType::Object) => Some("OBJECT"),
        Err(_) if overload.returns == "GEOGRAPHY" => Some("GEOGRAPHY"),
        _ => None,
    };
    if let Some(ty) = ty {
        let detail = format!("Unsupported return type for Snowscript UDF: {ty}");
        return Err(SfError::new("602001", "0A000", detail));
    }
    let read = on_stack(stack::STATEMENT, || {
        snowmock_sql::script::function_block(text, false)
    })?;
    match read {
        Err(error) if error.code == "001003" => Err(SfError::new(
            "090203",
            "42601",
            format!("Compilation of SQL UDF failed: {}", error.message),
        )),
        // The call fails for what only snowmock lacks.
        Err(error) if !error.code.starts_with("SNOWMOCK") => Err(error),
        _ => Ok(()),
    }
}

/// A type as the errors of a function's body show it.
fn shown(ty: SfType) -> String {
    match ty {
        SfType::Varchar { .. } => "VARCHAR(134217728)".to_string(),
        other => other.to_string(),
    }
}

/// Fails when the columns of a table function's body aren't those that it declares.
/// `nulls` tells which are `NULL` alone, which has any type.
///
/// # Errors
/// `090212` for another number of them, `090210` for one of another type.
fn check_columns(declared: &[(String, String)], actual: &[SfType], nulls: &[bool]) -> SfResult<()> {
    if declared.len() != actual.len() {
        return Err(SfError::new(
            "090212",
            "42601",
            format!(
                "Mismatch between declared return signature column count ({}) and actual column \
                 count ({})",
                declared.len(),
                actual.len()
            ),
        ));
    }
    let nulls = nulls.iter().copied().chain(std::iter::repeat(false));
    for (((name, ty), actual), is_null) in declared.iter().zip(actual).zip(nulls) {
        if is_null {
            continue;
        }
        let Ok(wanted) = snowmock_sql::type_of(ty) else {
            continue;
        };
        if !same_type(*actual, wanted) {
            return Err(SfError::new(
                "090210",
                "42601",
                format!(
                    "Declared return type '{ty}' for column '{name}' is incompatible with actual \
                     return type '{}'",
                    shown(*actual)
                ),
            ));
        }
    }
    Ok(())
}

impl CatalogExec<'_> {
    /// Fails for a DEFAULT that calls a function written in SQL, which a column
    /// that is added to a table can't have (recorded 2026-12-26).
    ///
    /// # Errors
    /// `002263`, and those of [`Self::expand_default`].
    pub(crate) fn no_functions(&self, column: &ColumnDef) -> SfResult<()> {
        let mut expanded = column.clone();
        self.expand_default(&mut expanded)?;
        match &column.default {
            Some(text) if expanded.default != column.default => Err(SfError::new(
                "002263",
                "22000",
                format!("SQL compilation error:\nInvalid column default expression [{text}]"),
            )),
            _ => Ok(()),
        }
    }

    /// Gives the DEFAULT of a new column the bodies of the functions that it calls,
    /// as Snowflake does when it creates the column: what becomes of the functions
    /// later changes nothing (recorded 2026-12-26).
    ///
    /// # Errors
    /// `002139` or `002141` for a function that doesn't exist, those of
    /// [`fitting`]; `SNOWMOCK-0001` for an argument that is no constant and for a
    /// body with more than an expression.
    pub(crate) fn expand_default(&self, column: &mut ColumnDef) -> SfResult<()> {
        let Some(text) = &column.default else {
            return Ok(());
        };
        let depth = snowmock_sql::stack_size(text);
        let calls = on_stack(depth, || snowmock_sql::default_calls(text))??;
        if calls.is_empty() {
            return Ok(());
        }
        let mut known = Known {
            store: self.store,
            creates: None,
            found: BTreeMap::new(),
        };
        let mut values = Vec::new();
        for call in &calls {
            let written = call.written();
            let overloads = match self.resolve_table(&written, "CREATE TABLE") {
                Ok((d, s, f)) => known.overloads(&[d, s, f], false)?,
                Err(_) => &[],
            };
            if overloads.is_empty() {
                return Err(match written.0.as_slice() {
                    [one] => snowmock_sql::unknown_function(one),
                    _ => SfError::new(
                        "002141",
                        "42601",
                        format!("SQL compilation error:\nUnknown user-defined function {written}."),
                    ),
                });
            }
            let types = call.constant_types().filter(|_| call.is_ready());
            let types = types.ok_or_else(|| {
                SfError::not_supported(format!(
                    "the function '{written}' in the DEFAULT of a column with an argument that is no constant"
                ))
            })?;
            let fits = fitting(call, overloads)?;
            let picked = pick(call, &types, &fits, overloads)?;
            let overload = &overloads[picked.at];
            let mut given = picked.casts.into_iter();
            let (mut slots, mut casts) = (Vec::new(), Vec::new());
            let all = fits.iter().find(|(at, _)| *at == picked.at);
            let all = all.map_or(&[][..], |(_, slots)| slots.as_slice());
            for (slot, parameter) in all.iter().zip(&overload.parameters) {
                slots.push((*slot, parameter.default.as_deref()));
                casts.push(match (slot, &parameter.default) {
                    (None, Some(_)) => {
                        // Its type isn't known here, and a cast could round it.
                        let ty = parameter.ty.clone()?;
                        let types = parameter.default.as_deref().map(constant).transpose()?;
                        cast(types.flatten(), ty)?
                    }
                    _ => given.next().flatten(),
                });
            }
            if overload.is_block() {
                return Err(SfError::new(
                    "002263",
                    "22000",
                    format!("SQL compilation error:\nInvalid column default expression [{text}]"),
                ));
            }
            let value = call.in_default(overload.body()?, &overload.names(), &slots, &casts)?;
            values.push((call.clone(), value));
        }
        let expanded = on_stack(depth, || snowmock_sql::with_default_calls(text, &values))??;
        column.default = Some(expanded);
        Ok(())
    }
}

/// The type of `text`, the default of a parameter, which has to be a constant.
fn constant(text: &str) -> SfResult<Option<SfType>> {
    snowmock_sql::constant_type_of(text)?.ok_or_else(|| {
        SfError::not_supported(
            "a function in the DEFAULT of a column whose own default is no constant",
        )
    })
}

impl CatalogExec<'_> {
    /// What the body of `overload` fails with on Snowflake too. Any other error can
    /// be one that only snowmock has, and is left for the call.
    fn known_failure(&self, error: SfError, overload: &Overload) -> SfResult<()> {
        let text = overload.body.as_deref().unwrap_or_default();
        match error.code.as_str() {
            // Snowflake reads it.
            "001003" if snowmock_sql::is_query_in_brackets(text) => Ok(()),
            "001003" => Err(SfError::new(
                "090203",
                "42601",
                format!("Compilation of SQL UDF failed: {}", error.message),
            )),
            // Of a function that Snowflake has and snowmock lacks.
            "002139" | "002141" if !self.calls_unknown(overload) => Ok(()),
            // Its own databases aren't here.
            "002003" if error.message.contains("'SNOWFLAKE.") => Ok(()),
            // Snowflake has a table of this name everywhere.
            "002003" if error.message.contains(".DUAL'") => Ok(()),
            // A text as the value of `OBJECT_AGG` (recorded 2027-01-01, #1300).
            "001044" if error.message.contains(crate::catalog_exec::OF_OBJECT_AGG) => Err(error),
            "000002" | "000008" | "000904" | "000947" | "002003" | "002139" | "002141"
            | "002150" | "002142" | "002143" | "002210" | "090206" | "090209" => Err(error),
            _ => Ok(()),
        }
    }

    /// Whether the body of `overload` calls a function that neither Snowflake nor the
    /// catalog has.
    fn calls_unknown(&self, overload: &Overload) -> bool {
        let Ok(text) = overload.body() else {
            return false;
        };
        let (store, variables) = (self.store, self.variables);
        let names = overload.names();
        let calls = on_stack(stack::STATEMENT, || {
            let body = read_body(store, variables, overload, text, &names, 1)?;
            Ok::<_, SfError>(body.query.function_calls())
        });
        let Ok(Ok(calls)) = calls else { return false };
        let mut known = Known {
            store,
            creates: None,
            found: BTreeMap::new(),
        };
        calls.iter().any(|call| {
            let Some(full) = call.full() else {
                return false;
            };
            full[0] != "SNOWFLAKE"
                && full[1] != "INFORMATION_SCHEMA"
                && known
                    .overloads(full, call.is_table())
                    .is_ok_and(<[_]>::is_empty)
        })
    }
}
