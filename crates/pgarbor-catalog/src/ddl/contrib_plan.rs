//! Extension specification types, version diffing, and installation plans for [`super`] (bundled
//! extensions).
use super::super::ext_spec::{DefItem, DefVal, FuncRef, OpClassItemSpec, QName};
use super::super::schema;
use crate::acl::RoleGraph;
use crate::builtin;
use crate::env::CatalogEnv;
use crate::model::ObjectAddress;
use crate::search_path::{SearchPath, SearchPathItem};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::array::Array;
use pgarbor_types::names::TypeName;
use pgarbor_types::{oids, Datum};

#[derive(PartialEq)]
pub(crate) struct TypeSpec {
    pub name: &'static str,
    /// Input, output, receive and send function names.
    pub io: [&'static str; 4],
    /// `pg_type.typlen`.
    pub len: i16,
    pub align: u8,
    pub category: u8,
    pub storage: u8,
    pub collatable: bool,
}

#[derive(PartialEq)]
pub(crate) struct FunctionSpec {
    pub(super) name: &'static str,
    /// (type name, parameter name, `pg_proc.proargmodes` letter).
    pub(super) args: &'static [(&'static str, &'static str, u8)],
    /// SQL default expressions aligned to the trailing IN/INOUT/VARIADIC parameters.
    pub(super) defaults: &'static [&'static str],
    pub(super) ret: &'static str,
    pub(super) retset: bool,
    pub(super) symbol: &'static str,
    pub(super) internal: bool,
    pub(super) volatility: u8,
    pub(super) strict: bool,
    pub(super) parallel: u8,
}

/// Execution flags for [`f`] and [`f_defaults`].
#[derive(Clone, Copy)]
pub(crate) struct FnAttrs {
    pub retset: bool,
    pub internal: bool,
    pub volatility: u8,
    pub strict: bool,
    pub parallel: u8,
}

pub(crate) const fn f(
    name: &'static str,
    args: &'static [(&'static str, &'static str, u8)],
    ret: &'static str,
    symbol: &'static str,
    attrs: FnAttrs,
) -> FunctionSpec {
    FunctionSpec {
        name,
        args,
        defaults: &[],
        ret,
        retset: attrs.retset,
        symbol,
        internal: attrs.internal,
        volatility: attrs.volatility,
        strict: attrs.strict,
        parallel: attrs.parallel,
    }
}

pub(crate) const fn f_defaults(
    name: &'static str,
    args: &'static [(&'static str, &'static str, u8)],
    defaults: &'static [&'static str],
    ret: &'static str,
    symbol: &'static str,
    attrs: FnAttrs,
) -> FunctionSpec {
    FunctionSpec {
        name,
        args,
        defaults,
        ret,
        retset: attrs.retset,
        symbol,
        internal: attrs.internal,
        volatility: attrs.volatility,
        strict: attrs.strict,
        parallel: attrs.parallel,
    }
}

#[derive(PartialEq)]
pub(crate) struct AggSpec {
    pub name: &'static str,
    pub ty: &'static str,
    pub transfn: &'static str,
    pub sortop: &'static str,
}

#[derive(PartialEq)]
pub(crate) struct OperatorSpec {
    pub(super) name: &'static str,
    pub(super) left: &'static str,
    pub(super) right: &'static str,
    pub(super) function: &'static str,
    commutator: &'static str,
    negator: &'static str,
    restrict: &'static str,
    join: &'static str,
    hashes: bool,
    merges: bool,
}

/// Algebraic and planner metadata for [`op`].
#[derive(Clone, Copy)]
pub(crate) struct OpMeta {
    pub commutator: &'static str,
    pub negator: &'static str,
    pub restrict: &'static str,
    pub join: &'static str,
    pub hashes: bool,
    pub merges: bool,
}

pub(crate) const fn op(
    name: &'static str,
    left: &'static str,
    right: &'static str,
    function: &'static str,
    meta: OpMeta,
) -> OperatorSpec {
    OperatorSpec {
        name,
        left,
        right,
        function,
        commutator: meta.commutator,
        negator: meta.negator,
        restrict: meta.restrict,
        join: meta.join,
        hashes: meta.hashes,
        merges: meta.merges,
    }
}

#[derive(PartialEq)]
pub(crate) struct CastSpec {
    pub(super) source: &'static str,
    pub(super) target: &'static str,
    /// Empty for a binary-coercible cast.
    pub(super) function: &'static str,
    pub(super) context: u8,
}

pub(crate) const fn cast(source: &'static str, target: &'static str, function: &'static str, context: u8, _method: u8) -> CastSpec {
    CastSpec { source, target, function, context }
}

/// Strategy number, name, operand types and sort family of an operator of a family.
type ClassOperator = (i32, &'static str, &'static str, &'static str, &'static str);
/// Support number, operand types, name and argument types of a function of a family.
type ClassFunction = (i32, &'static str, &'static str, &'static str, &'static [&'static str]);

/// An operator class and the members of its operator family, which has the same name.
#[derive(PartialEq)]
pub(crate) struct OpClassSpec {
    pub name: &'static str,
    pub method: &'static str,
    pub ty: &'static str,
    pub default: bool,
    /// `STORAGE` type, or empty.
    pub storage: &'static str,
    /// (strategy, operator, left type, right type, sort family of an ordering operator).
    pub operators: &'static [ClassOperator],
    /// (support number, left type, right type, function, its argument types).
    pub functions: &'static [ClassFunction],
}

/// Objects that the same versions of an extension have.
pub(crate) struct Script {
    /// First and last index into [`Control::versions`].
    pub versions: (usize, usize),
    pub types: &'static [TypeSpec],
    pub functions: &'static [FunctionSpec],
    pub aggregates: &'static [AggSpec],
    pub operators: &'static [OperatorSpec],
    pub casts: &'static [CastSpec],
    pub opclasses: &'static [OpClassSpec],
}

/// An extension's control file.
pub(crate) struct Control {
    pub name: &'static str,
    /// Every version `CREATE EXTENSION` can install, oldest first. The last is the default.
    pub versions: &'static [&'static str],
    /// First version whose functions are marked as `scripts` says. Before it all are PARALLEL UNSAFE.
    pub parallel_from: usize,
    pub comment: &'static str,
    pub trusted: bool,
    pub relocatable: bool,
    /// The schema the extension must live in.
    pub schema: Option<&'static str>,
    pub requires: &'static [&'static str],
    pub scripts: &'static [Script],
    /// Statements run through the SQL layer after the objects of `scripts` exist: functions with SQL
    /// bodies and what is built on them.
    pub sql: &'static [&'static str],
    /// Row types made before the functions of `scripts`: name, then (column, type).
    pub composites: &'static [(&'static str, &'static [(&'static str, &'static str)])],
}

impl Control {
    pub fn default_version(&self) -> &'static str {
        self.versions.last().copied().unwrap_or_default()
    }

    /// What the scripts make for `version`.
    pub(super) fn contents(&self, version: usize) -> Contents {
        let scripts = || self.scripts.iter().filter(move |s| (s.versions.0..=s.versions.1).contains(&version));
        Contents {
            types: scripts().flat_map(|s| s.types).collect(),
            functions: scripts().flat_map(|s| s.functions).collect(),
            aggregates: scripts().flat_map(|s| s.aggregates).collect(),
            operators: scripts().flat_map(|s| s.operators).collect(),
            casts: scripts().flat_map(|s| s.casts).collect(),
            opclasses: scripts().flat_map(|s| s.opclasses).collect(),
            parallel: version >= self.parallel_from,
        }
    }

    /// `requires` as the `name[]` the catalog views show.
    pub fn requires_datum(&self) -> Datum {
        if self.requires.is_empty() {
            return Datum::Null;
        }
        let names = self.requires.iter().map(|n| Datum::text(*n)).collect();
        Datum::Array(Box::new(Array::from_vec(oids::NAME, names)))
    }
}

pub(super) const NOTHING: Control = Control {
    name: "",
    versions: &[],
    parallel_from: 0,
    comment: "",
    trusted: true,
    relocatable: true,
    schema: None,
    requires: &[],
    scripts: &[],
    sql: &[],
    composites: &[],
};

/// The objects of one version of an extension, or some of them.
pub(super) struct Contents {
    pub(super) types: Vec<&'static TypeSpec>,
    pub(super) functions: Vec<&'static FunctionSpec>,
    pub(super) aggregates: Vec<&'static AggSpec>,
    pub(super) operators: Vec<&'static OperatorSpec>,
    pub(super) casts: Vec<&'static CastSpec>,
    pub(super) opclasses: Vec<&'static OpClassSpec>,
    /// The functions are marked as they say.
    pub(super) parallel: bool,
}

/// What an update changes in an operator family.
pub(super) struct FamilyChange {
    pub(super) name: &'static str,
    pub(super) method: &'static str,
    pub(super) operators: Vec<&'static ClassOperator>,
    pub(super) functions: Vec<&'static ClassFunction>,
    /// Operator members that the new version no longer has.
    pub(super) removed: Vec<&'static ClassOperator>,
}

/// What an update does.
pub(super) struct Changes {
    pub(super) add: Contents,
    pub(super) families: Vec<FamilyChange>,
    /// Operators and functions that the new version drops.
    pub(super) dropped: Vec<&'static OperatorSpec>,
    pub(super) dropped_fns: Vec<&'static FunctionSpec>,
}

/// What `new` has that `old` has not. `None` if something of `old` is gone.
fn added<T: PartialEq>(old: &[&'static T], new: &[&'static T]) -> Option<Vec<&'static T>> {
    if !old.iter().all(|o| new.contains(o)) {
        return None;
    }
    Some(new.iter().copied().filter(|n| !old.contains(n)).collect())
}

impl Contents {
    /// What an update from here to `new` creates, and what it adds to families that exist. `None` if it
    /// also changes or drops something else.
    pub(super) fn changes(&self, new: &Contents) -> Option<Changes> {
        let mut families = Vec::new();
        for old in &self.opclasses {
            let new = new.opclasses.iter().find(|n| n.name == old.name && n.method == old.method)?;
            if (new.ty, new.default, new.storage) != (old.ty, old.default, old.storage) {
                return None;
            }
            let operators: Vec<_> = new.operators.iter().filter(|o| !old.operators.contains(o)).collect();
            let removed: Vec<_> = old.operators.iter().filter(|o| !new.operators.contains(o)).collect();
            let functions = added(&old.functions.iter().collect::<Vec<_>>(), &new.functions.iter().collect::<Vec<_>>())?;
            if !operators.is_empty() || !functions.is_empty() || !removed.is_empty() {
                families.push(FamilyChange { name: old.name, method: old.method, operators, functions, removed });
            }
        }
        let is_new = |n: &&'static OpClassSpec| !self.opclasses.iter().any(|o| o.name == n.name && o.method == n.method);
        let contents = Contents {
            types: added(&self.types, &new.types)?,
            functions: new.functions.iter().copied().filter(|f| !self.functions.contains(f)).collect(),
            aggregates: added(&self.aggregates, &new.aggregates)?,
            operators: new.operators.iter().copied().filter(|o| !self.operators.contains(o)).collect(),
            casts: added(&self.casts, &new.casts)?,
            opclasses: new.opclasses.iter().copied().filter(is_new).collect(),
            parallel: new.parallel,
        };
        let dropped = self.operators.iter().copied().filter(|o| !new.operators.contains(o)).collect();
        let dropped_fns = self.functions.iter().copied().filter(|f| !new.functions.contains(f)).collect();
        Some(Changes { add: contents, families, dropped, dropped_fns })
    }
}

/// A `CREATE EXTENSION` that passed the checks made before anything is created. The caller installs
/// [`missing`](Self::missing) first, then calls `CatalogTxn::install_extension` and runs the statements
/// it returns, all as [`script_role`](Self::script_role) with [`script_path`](Self::script_path). Or an
/// `ALTER EXTENSION ... UPDATE`, which `CatalogTxn::update_extension` carries out the same way.
#[derive(Clone)]
pub struct ExtensionPlan {
    pub(super) control: &'static Control,
    pub(super) version: usize,
    /// The version an update starts from.
    pub(super) from: Option<usize>,
    pub(super) namespace: Oid,
    pub(super) owner: Oid,
    /// Required extensions that `CASCADE` installs, in order.
    pub missing: Vec<&'static str>,
}

impl ExtensionPlan {
    pub fn name(&self) -> &'static str {
        self.control.name
    }

    pub fn is_update(&self) -> bool {
        self.from.is_some()
    }

    /// PG `execute_extension_script`: a trusted extension's script runs as the bootstrap superuser
    /// when the installing role is not a superuser itself but may create in the database.
    pub fn script_role(&self, env: &CatalogEnv) -> Result<Oid> {
        let graph = RoleGraph::build(env.snapshot(), env.database())?;
        if graph.is_superuser(self.owner) {
            return Ok(self.owner);
        }
        let action = if self.is_update() { "update" } else { "create" };
        let denied = |need: &str| {
            PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to {action} extension \"{}\"", self.control.name))
                .with_hint(format!("Must {need} to {action} this extension."))
        };
        if !self.control.trusted {
            return Err(denied("be superuser"));
        }
        schema::check_database_create(env.snapshot(), &graph, env.database(), self.owner)
            .map_err(|_| denied("have CREATE privilege on current database"))?;
        Ok(builtin::BOOTSTRAP_SUPERUSER)
    }

    /// The search path of the script: the extension's schema, then those of the extensions it requires.
    pub fn script_path(&self, env: &CatalogEnv) -> SearchPath {
        let required = self.control.requires.iter().filter_map(|dep| {
            let oid = env.extension_oid(dep)?;
            env.snapshot().user_extension(oid).map(|e| e.namespace)
        });
        let required = required.filter(|&namespace| namespace != builtin::PG_CATALOG_NAMESPACE);
        let mut items: Vec<SearchPathItem> = Vec::new();
        // The target comes first even when it is pg_catalog: it is where the script creates.
        for namespace in std::iter::once(self.namespace).chain(required) {
            let Some(schema) = env.snapshot().namespace(namespace) else { continue };
            let item = SearchPathItem::Name(schema.name.clone());
            if !items.contains(&item) {
                items.push(item);
            }
        }
        items.push(SearchPathItem::Name("pg_temp".to_string()));
        SearchPath { items }
    }

    /// Replace `@extschema@` placeholders with the extension's quoted target schema name,
    /// matching PostgreSQL's `execute_extension_script`.
    pub fn substitute_extschema(&self, env: &CatalogEnv, sql: &str) -> Result<String> {
        if !sql.contains("@extschema@") {
            return Ok(sql.to_string());
        }
        let name = env
            .snapshot()
            .namespace(self.namespace)
            .map(|n| n.name.as_str())
            .ok_or_else(|| crate::errors::cache_lookup_failed("namespace", self.namespace))?;
        let quoted = pgarbor_types::text::format::quote_identifier(name)?;
        Ok(sql.replace("@extschema@", &quoted))
    }
}

/// The type names and schema of the extension being installed.
pub(super) struct Installing {
    pub(super) schema: String,
    pub(super) namespace: Oid,
    pub(super) own: Vec<(&'static str, Oid)>,
    /// Name and schema of each type of the extensions this one requires.
    pub(super) required: Vec<(String, String)>,
    pub(super) members: Vec<ObjectAddress>,
}

impl Installing {
    pub(super) fn qname(&self, name: &str) -> QName {
        QName { schema: Some(self.schema.clone()), name: name.to_string() }
    }

    /// A script's type name (`_x` = array of `x`), qualified.
    pub(super) fn type_name(&self, name: &str) -> TypeName {
        let (element, dims) = match name.strip_prefix('_') {
            Some(e) => (e, 1),
            None => (name, 0),
        };
        let schema = if self.own.iter().any(|(n, _)| *n == element) {
            self.schema.clone()
        } else {
            let required = self.required.iter().find(|(n, _)| n == element);
            required.map_or_else(|| "pg_catalog".to_string(), |(_, schema)| schema.clone())
        };
        TypeName {
            schema: Some(schema),
            name: element.to_string(),
            quoted: true,
            typmods: Vec::new(),
            array_dims: dims,
            interval_range: None,
            deferred_typmod: None,
        }
    }
}

/// The CREATE OPERATOR clauses of `o`.
pub(super) fn operator_definition(x: &Installing, o: &OperatorSpec, all: &Contents) -> Vec<DefItem> {
    let function = |n: &str| DefVal::Type { tn: x.type_name(o.right), setof: false, qname: Some(x.qname(n)) };
    let estimator = |n: &str| DefVal::Type {
        tn: x.type_name(o.right),
        setof: false,
        qname: Some(if all.functions.iter().any(|f| f.name == n) {
            x.qname(n)
        } else {
            QName { schema: Some("pg_catalog".to_string()), name: n.to_string() }
        }),
    };
    let typed = |n: &str| DefVal::Type { tn: x.type_name(n), setof: false, qname: None };
    let mut defs = vec![def("function", function(o.function)), def("rightarg", typed(o.right))];
    if !o.left.is_empty() {
        defs.push(def("leftarg", typed(o.left)));
    }
    for (key, name) in [("commutator", o.commutator), ("negator", o.negator)] {
        if !name.is_empty() {
            defs.push(def(key, DefVal::Oper(x.qname(name))));
        }
    }
    for (key, name) in [("restrict", o.restrict), ("join", o.join)] {
        if !name.is_empty() {
            defs.push(def(key, estimator(name)));
        }
    }
    for (key, set) in [("hashes", o.hashes), ("merges", o.merges)] {
        if set {
            defs.push(def(key, DefVal::Str("true".to_string())));
        }
    }
    defs
}

/// The members of an operator family. An operator or function of the extension itself is in its schema.
pub(super) fn family_items(x: &Installing, operators: &[&ClassOperator], functions: &[&ClassFunction], all: &Contents) -> Vec<OpClassItemSpec> {
    let catalog = |name: &str| QName { schema: Some("pg_catalog".to_string()), name: name.to_string() };
    let mut items = Vec::new();
    for (number, name, left, right, family) in operators {
        let own = all.operators.iter().any(|o| o.name == *name && o.left == *left && o.right == *right);
        items.push(OpClassItemSpec::Operator {
            number: *number,
            op: if own { x.qname(name) } else { catalog(name) },
            types: Some((Some(x.type_name(left)), Some(x.type_name(right)))),
            order_family: (!family.is_empty()).then(|| catalog(family)),
        });
    }
    for (number, left, right, name, args) in functions {
        let own = all.functions.iter().any(|f| f.name == *name);
        let args = args.iter().map(|a| x.type_name(a)).collect();
        items.push(OpClassItemSpec::Function {
            number: *number,
            types: Some(vec![Some(x.type_name(left)), Some(x.type_name(right))]),
            func: FuncRef { name: if own { x.qname(name) } else { catalog(name) }, args: Some(args) },
        });
    }
    items
}

pub(super) fn def(name: &str, value: DefVal) -> DefItem {
    DefItem { name: name.to_string(), value: Some(value), pos: None, arg_pos: None }
}
