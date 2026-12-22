//! The bundled extensions: their control data and the installer that runs an extension's object
//! list through the ordinary DDL paths, recording what it made as members. PostgreSQL ships these
//! as `contrib` modules (`*.control` plus SQL scripts); PGArbor's C functions are built in
//! (`pgarbor_types::contrib`). Lease CAT-EXT-05.
use super::ext_spec::{AggArgSpec, AggArgsSpec, DefItem, DefVal, FuncRef, QName};
use super::contrib_scripts as scripts;
use super::typedef::non_canonical_array_name;
use crate::builtin;
use crate::model::*;
use crate::naming;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::names::TypeName;

const LEASE: &str = "CAT-EXT-05";

pub(crate) struct TypeSpec {
    pub name: &'static str,
    /// Input, output, receive and send function names.
    pub io: [&'static str; 4],
    pub category: u8,
    pub storage: u8,
    pub collatable: bool,
}

pub(crate) struct FunctionSpec {
    name: &'static str,
    /// (type name, parameter name, `pg_proc.proargmodes` letter).
    args: &'static [(&'static str, &'static str, u8)],
    ret: &'static str,
    retset: bool,
    symbol: &'static str,
    internal: bool,
    volatility: u8,
    strict: bool,
    parallel: u8,
}

#[allow(clippy::too_many_arguments)]
pub(crate) const fn f(
    name: &'static str,
    args: &'static [(&'static str, &'static str, u8)],
    ret: &'static str,
    retset: bool,
    symbol: &'static str,
    internal: bool,
    volatility: u8,
    strict: bool,
    parallel: u8,
) -> FunctionSpec {
    FunctionSpec { name, args, ret, retset, symbol, internal, volatility, strict, parallel }
}

pub(crate) struct AggSpec {
    pub name: &'static str,
    pub ty: &'static str,
    pub transfn: &'static str,
    pub sortop: &'static str,
}

pub(crate) struct OperatorSpec {
    name: &'static str,
    left: &'static str,
    right: &'static str,
    function: &'static str,
    commutator: &'static str,
    negator: &'static str,
    restrict: &'static str,
    join: &'static str,
    hashes: bool,
    merges: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) const fn op(
    name: &'static str,
    left: &'static str,
    right: &'static str,
    function: &'static str,
    commutator: &'static str,
    negator: &'static str,
    restrict: &'static str,
    join: &'static str,
    hashes: bool,
    merges: bool,
) -> OperatorSpec {
    OperatorSpec { name, left, right, function, commutator, negator, restrict, join, hashes, merges }
}

pub(crate) struct CastSpec {
    source: &'static str,
    target: &'static str,
    /// Empty for a binary-coercible cast.
    function: &'static str,
    context: u8,
}

pub(crate) const fn cast(source: &'static str, target: &'static str, function: &'static str, context: u8, _method: u8) -> CastSpec {
    CastSpec { source, target, function, context }
}

pub(crate) struct Script {
    pub types: &'static [TypeSpec],
    pub functions: &'static [FunctionSpec],
    pub aggregates: &'static [AggSpec],
    pub operators: &'static [OperatorSpec],
    pub casts: &'static [CastSpec],
}

/// An extension's control file.
pub(crate) struct Control {
    pub name: &'static str,
    pub version: &'static str,
    /// Versions PostgreSQL can also install or update to; PGArbor has only `version`.
    pub other_versions: &'static [&'static str],
    pub comment: &'static str,
    pub trusted: bool,
    pub relocatable: bool,
    pub requires: &'static [&'static str],
    pub script: &'static Script,
}

pub(crate) static CONTROLS: &[Control] = &[
    Control {
        name: "citext",
        version: "1.8",
        other_versions: &["1.4", "1.5", "1.6", "1.7"],
        comment: "data type for case-insensitive character strings",
        trusted: true,
        relocatable: true,
        requires: &[],
        script: &scripts::CITEXT,
    },
    Control {
        name: "hstore",
        version: "1.8",
        other_versions: &["1.4", "1.5", "1.6", "1.7"],
        comment: "data type for storing sets of (key, value) pairs",
        trusted: true,
        relocatable: true,
        requires: &[],
        script: &scripts::HSTORE,
    },
];

pub(crate) fn control(name: &str) -> Option<&'static Control> {
    CONTROLS.iter().find(|c| c.name == name)
}

/// The type names and schema of the extension being installed.
struct Installing {
    schema: String,
    namespace: Oid,
    own: Vec<(&'static str, Oid)>,
    members: Vec<ObjectAddress>,
}

impl Installing {
    fn qname(&self, name: &str) -> QName {
        QName { schema: Some(self.schema.clone()), name: name.to_string() }
    }

    /// A script's type name (`_x` = array of `x`), qualified.
    fn type_name(&self, name: &str) -> TypeName {
        let (element, dims) = match name.strip_prefix('_') {
            Some(e) => (e, 1),
            None => (name, 0),
        };
        let own = self.own.iter().any(|(n, _)| *n == element);
        TypeName {
            schema: Some(if own { self.schema.clone() } else { "pg_catalog".to_string() }),
            name: element.to_string(),
            quoted: true,
            typmods: Vec::new(),
            array_dims: dims,
            interval_range: None,
        }
    }
}

fn def(name: &str, value: DefVal) -> DefItem {
    DefItem { name: name.to_string(), value: Some(value), pos: None }
}

impl<'a> CatalogTxn<'a> {
    /// Run `control`'s object list in schema `namespace` and return the members.
    pub(super) fn install_objects(&mut self, control: &Control, namespace: Oid) -> Result<Vec<ObjectAddress>> {
        let env = self.env()?;
        let schema = env.snapshot().namespace(namespace).ok_or_else(|| crate::errors::cache_lookup_failed("namespace", namespace))?.name.clone();
        let mut x = Installing { schema, namespace, own: Vec::new(), members: Vec::new() };
        let script = control.script;
        for t in script.types {
            self.check_type_name_free(namespace, t.name)?;
            let oid = self.put_shell_type(namespace, t.name)?;
            x.own.push((t.name, oid));
            x.members.push(ObjectAddress::type_(oid));
        }
        // I/O functions come first in the list, while their types are still shells.
        let io = |name: &str| script.types.iter().any(|t| t.io.contains(&name));
        for spec in script.functions.iter().filter(|s| io(s.name)) {
            self.install_function(&mut x, spec)?;
        }
        for t in script.types {
            self.install_type(&x, t)?;
        }
        for spec in script.functions.iter().filter(|s| !io(s.name)) {
            self.install_function(&mut x, spec)?;
        }
        for o in script.operators {
            let function = |n: &str| DefVal::Type { tn: x.type_name(o.right), setof: false, qname: Some(x.qname(n)) };
            let estimator = |n: &str| DefVal::Type {
                tn: x.type_name(o.right),
                setof: false,
                qname: Some(QName { schema: Some("pg_catalog".to_string()), name: n.to_string() }),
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
            let oid = self.create_operator(&x.qname(o.name), &defs)?;
            x.members.push(ObjectAddress::new(ObjClass::Operator, oid));
        }
        for a in script.aggregates {
            let ty = x.type_name(a.ty);
            let arg = AggArgSpec { name: String::new(), ty: ty.clone(), mode: b'i', explicit_mode: false };
            let args = AggArgsSpec { args: vec![arg], order_by_at: -1, star: false };
            let function = DefVal::Type { tn: ty.clone(), setof: false, qname: Some(x.qname(a.transfn)) };
            let defs = [
                def("sfunc", function.clone()),
                def("stype", DefVal::Type { tn: ty, setof: false, qname: None }),
                def("combinefunc", function),
                def("sortop", DefVal::Oper(x.qname(a.sortop))),
                def("parallel", DefVal::Str("safe".to_string())),
            ];
            let oid = self.create_aggregate(false, &x.qname(a.name), Some(&args), &defs)?;
            x.members.push(ObjectAddress::proc(oid));
        }
        for c in script.casts {
            let (source, target) = (x.type_name(c.source), x.type_name(c.target));
            let function = (!c.function.is_empty()).then(|| FuncRef { name: x.qname(c.function), args: Some(vec![source.clone()]) });
            let oid = self.create_cast(&source, &target, function.as_ref(), false, c.context)?;
            x.members.push(ObjectAddress::new(ObjClass::Cast, oid));
        }
        Ok(x.members)
    }

    fn script_type(&mut self, x: &Installing, name: &str) -> Result<Oid> {
        if let Some((_, oid)) = x.own.iter().find(|(n, _)| *n == name) {
            return Ok(*oid);
        }
        let env = self.env()?;
        super::ext_operator::resolve_tn(&env, &x.type_name(name))
    }

    fn install_function(&mut self, x: &mut Installing, spec: &'static FunctionSpec) -> Result<()> {
        let mut args = Vec::new();
        for (ty, name, mode) in spec.args {
            let mode = match mode {
                b'o' => ArgMode::Out,
                b'b' => ArgMode::InOut,
                b'v' => ArgMode::Variadic,
                b't' => ArgMode::Table,
                _ => ArgMode::In,
            };
            args.push(FuncArg { name: name.to_string(), type_oid: self.script_type(x, ty)?, mode, default: None });
        }
        let function = Function {
            oid: 0,
            name: spec.name.to_string(),
            namespace: x.namespace,
            owner: self.current_user(),
            kind: FuncKind::Function,
            language: if spec.internal { builtin::LANG_INTERNAL } else { builtin::LANG_C },
            args,
            ret: self.script_type(x, spec.ret)?,
            retset: spec.retset,
            volatility: match spec.volatility {
                b'i' => FuncVolatility::Immutable,
                b's' => FuncVolatility::Stable,
                _ => FuncVolatility::Volatile,
            },
            strict: spec.strict,
            security_definer: false,
            leakproof: false,
            parallel: spec.parallel,
            cost: 1.0,
            rows: if spec.retset { 1000.0 } else { 0.0 },
            body: spec.symbol.to_string(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
        };
        let oid = self.store_function(&function, false)?;
        x.members.push(ObjectAddress::proc(oid));
        Ok(())
    }

    /// Turn the shell type into the extension's base type.
    fn install_type(&mut self, x: &Installing, spec: &TypeSpec) -> Result<()> {
        let env = self.env()?;
        let Some((_, oid)) = x.own.iter().find(|(n, _)| *n == spec.name) else {
            return Err(PgError::internal("extension type has no shell"));
        };
        let shell = env.snapshot().type_obj(*oid).ok_or_else(|| crate::errors::cache_lookup_failed("type", *oid))?.clone();
        let mut ids = [0; 4];
        let mut symbols: [String; 4] = Default::default();
        for (i, name) in spec.io.iter().enumerate() {
            if name.is_empty() {
                continue;
            }
            let found = x.members.iter().find_map(|m| {
                env.snapshot().function(m.oid).filter(|f| f.name == *name).map(|f| (f.oid, f.body.clone()))
            });
            (ids[i], symbols[i]) =
                found.ok_or_else(|| PgError::unimplemented(LEASE, format!("extension type function {name}")))?;
        }
        let [input, output, receive, send] = ids;
        let [input_symbol, output_symbol, receive_symbol, send_symbol] = symbols;
        let base = BaseTypeDef {
            input,
            output,
            receive,
            send,
            input_symbol,
            output_symbol,
            receive_symbol,
            send_symbol,
            len: -1,
            byval: false,
            category: spec.category,
            preferred: false,
            delim: b',',
            elem: 0,
            align: b'i',
            storage: spec.storage,
            collation: if spec.collatable { pgarbor_types::oids::DEFAULT_COLLATION } else { 0 },
            default: None,
        };
        let array_type = self.new_oid()?;
        let snap = self.snapshot()?;
        let array_name = naming::choose_array_type_name(&snap, x.namespace, spec.name, &[])?;
        self.put(CatalogObject::Type(TypeObj {
            array_type,
            array_type_name: non_canonical_array_name(spec.name, array_name),
            def: TypeDef::Base(Box::new(base)),
            ..shell
        }))
    }

    /// Only a superuser may install extensions (PostgreSQL also lets trusted ones run as the
    /// bootstrap superuser, which PGArbor does not do yet).
    pub(super) fn require_extension_install(&mut self, control: &Control) -> Result<()> {
        let cur = self.current_user();
        if self.is_superuser(cur)? {
            return Ok(());
        }
        if control.trusted {
            return Err(PgError::unimplemented(LEASE, "installing a trusted extension as a non-superuser"));
        }
        Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to create extension \"{}\"", control.name))
            .with_hint("Must be superuser to create this extension."))
    }
}
