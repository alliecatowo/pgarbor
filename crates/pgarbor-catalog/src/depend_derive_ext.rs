//! Dependency derivation for extensibility objects (`derive_ext`).
use super::{push, DepEntry};
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::Oid;

/// Edges of the extensibility objects (amendment pgarbor-catalog-09), PG `makeOperatorDependencies`,
/// `AggregateCreate`, `CreateOpFamily`/`DefineOpClass`/`storeOperators`/`storeProcedures`,
/// `CastCreate`, `ConversionCreate`, `CollationCreate`, `InsertExtensionTuple` + `recordDependencyOnCurrentExtension`.
pub(in crate::depend) fn derive_ext(snapshot: &CatalogSnapshot, e: &ExtObject, out: &mut Vec<DepEntry>) {
    let proc = ObjectAddress::proc;
    let opr = |o: Oid| ObjectAddress::new(ObjClass::Operator, o);
    match e {
        // Entries of a dropped schema are removed when the statement finishes.
        ExtObject::DefaultAcl(_) | ExtObject::DependEdits(_) | ExtObject::BuiltinOperatorLink(_) => {}
        ExtObject::Publication(_) | ExtObject::Subscription(_) => {}
        // PG `publication_add_relation`: the row goes with its publication or its table; the columns
        // of the column list and what the row filter names block a DROP, or take the row under CASCADE.
        ExtObject::PublicationRel(p) => {
            let me = ObjectAddress::new(ObjClass::PublicationRel, p.oid);
            push(out, me, ObjectAddress::new(ObjClass::Publication, p.publication), DepType::Auto);
            push(out, me, ObjectAddress::relation(p.relid), DepType::Auto);
            for attnum in p.columns.iter().flatten() {
                push(out, me, ObjectAddress::column(p.relid, *attnum), DepType::Normal);
            }
            let own = |d: &ObjectAddress| d.class == ObjClass::Relation && d.oid == p.relid && d.sub_id == 0;
            for d in p.qual.iter().flat_map(|q| &q.depends_on).filter(|d| !own(d)) {
                push(out, me, *d, DepType::Normal);
            }
        }
        ExtObject::PublicationSchema(p) => {
            let me = ObjectAddress::new(ObjClass::PublicationNamespace, p.oid);
            push(out, me, ObjectAddress::new(ObjClass::Publication, p.publication), DepType::Auto);
            push(out, me, ObjectAddress::namespace(p.schema), DepType::Auto);
        }
        ExtObject::Operator(o) => {
            let me = opr(o.oid);
            push(out, me, ObjectAddress::namespace(o.namespace), DepType::Normal);
            for t in [o.left, o.right, o.result] {
                if t != 0 {
                    push(out, me, ObjectAddress::type_(t), DepType::Normal);
                }
            }
            for f in [o.proc, o.restrict, o.join] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
        }
        ExtObject::Aggregate(a) => {
            let me = proc(a.fnoid);
            for f in [a.transfn, a.finalfn, a.combinefn, a.serialfn, a.deserialfn, a.mtransfn, a.minvtransfn, a.mfinalfn] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
            if a.sortop != 0 {
                push(out, me, opr(a.sortop), DepType::Normal);
            }
            for t in [a.transtype, a.mtranstype] {
                if t != 0 {
                    push(out, me, ObjectAddress::type_(t), DepType::Normal);
                }
            }
        }
        ExtObject::OpFamily(f) => {
            let me = ObjectAddress::new(ObjClass::OpFamily, f.oid);
            push(out, me, ObjectAddress::new(ObjClass::AccessMethod, f.method), DepType::Auto);
            push(out, me, ObjectAddress::namespace(f.namespace), DepType::Normal);
            for m in &f.operators {
                let dep = ObjectAddress::new(ObjClass::AmOp, m.oid);
                let hard = m.opclass != 0;
                push(out, dep, opr(m.operator), if hard { DepType::Normal } else { DepType::Auto });
                if hard {
                    push(out, dep, ObjectAddress::new(ObjClass::OpClass, m.opclass), DepType::Internal);
                } else {
                    push(out, dep, me, DepType::Auto);
                }
                if m.sortfamily != 0 {
                    push(out, dep, ObjectAddress::new(ObjClass::OpFamily, m.sortfamily), DepType::Normal);
                }
            }
            for m in &f.procs {
                let dep = ObjectAddress::new(ObjClass::AmProc, m.oid);
                let hard = m.opclass != 0;
                push(out, dep, proc(m.proc), if hard { DepType::Normal } else { DepType::Auto });
                if hard {
                    push(out, dep, ObjectAddress::new(ObjClass::OpClass, m.opclass), DepType::Internal);
                } else {
                    push(out, dep, me, DepType::Auto);
                }
            }
        }
        ExtObject::OpClass(c) => {
            let me = ObjectAddress::new(ObjClass::OpClass, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
            push(out, me, ObjectAddress::new(ObjClass::OpFamily, c.family), DepType::Auto);
            push(out, me, ObjectAddress::type_(c.input_type), DepType::Normal);
            if c.key_type != 0 {
                push(out, me, ObjectAddress::type_(c.key_type), DepType::Normal);
            }
        }
        ExtObject::Cast(c) => {
            let me = ObjectAddress::new(ObjClass::Cast, c.oid);
            push(out, me, ObjectAddress::type_(c.source), DepType::Normal);
            push(out, me, ObjectAddress::type_(c.target), DepType::Normal);
            if c.func != 0 {
                push(out, me, proc(c.func), DepType::Normal);
            }
            // A function whose argument or result only reaches the cast's types through another
            // cast depends on that cast too (PG `CastCreate`'s `incastid` / `outcastid`).
            if let Some(f) = snapshot.function(c.func) {
                let into = f.in_arg_types().first().map(|&arg| (c.source, arg));
                for (from, to) in into.into_iter().chain([(f.ret, c.target)]) {
                    if let Some(via) = snapshot.user_casts().find(|v| v.source == from && v.target == to) {
                        push(out, me, ObjectAddress::new(ObjClass::Cast, via.oid), DepType::Normal);
                    }
                }
            }
        }
        ExtObject::EventTrigger(t) => {
            let me = ObjectAddress::new(ObjClass::EventTrigger, t.oid);
            push(out, me, proc(t.func), DepType::Normal);
        }
        // A built-in routine depends on nothing that can be dropped.
        ExtObject::BuiltinSchemaAcl(_) | ExtObject::BuiltinObjectAcl(_) => {}
        ExtObject::BuiltinRoutineAcl(_) | ExtObject::DroppedBuiltin(_) => {}
        // PG `changeDependencyFor`: a pinned object moved out of a pinned schema starts to depend on the new one.
        ExtObject::BuiltinNamed(b) => {
            if b.namespace != crate::builtin::PG_CATALOG_NAMESPACE {
                let class = if b.family { ObjClass::OpFamily } else { ObjClass::OpClass };
                push(out, ObjectAddress::new(class, b.oid), ObjectAddress::namespace(b.namespace), DepType::Normal);
            }
        }
        // Removed with the relation (`CatalogTxn::remove`).
        ExtObject::TypeAcl(_) | ExtObject::BuiltinRelationAcl(_) => {}
        ExtObject::RoleSetting(_) => {}
        ExtObject::ForeignDataWrapper(w) => {
            let me = ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid);
            for f in [w.handler, w.validator] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
        }
        ExtObject::ForeignServer(s) => {
            let me = ObjectAddress::new(ObjClass::ForeignServer, s.oid);
            push(out, me, ObjectAddress::new(ObjClass::ForeignDataWrapper, s.wrapper), DepType::Normal);
        }
        ExtObject::UserMapping(m) => {
            let me = ObjectAddress::new(ObjClass::UserMapping, m.oid);
            push(out, me, ObjectAddress::new(ObjClass::ForeignServer, m.server), DepType::Normal);
        }
        ExtObject::AccessMethod(a) => {
            let me = ObjectAddress::new(ObjClass::AccessMethod, a.oid);
            push(out, me, proc(a.handler), DepType::Normal);
        }
        ExtObject::Conversion(c) => {
            let me = ObjectAddress::new(ObjClass::Conversion, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
            push(out, me, proc(c.proc), DepType::Normal);
        }
        ExtObject::Collation(c) => {
            let me = ObjectAddress::new(ObjClass::Collation, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
        }
        ExtObject::TsConfig(c) => {
            let me = ObjectAddress::new(ObjClass::TsConfig, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
            let dictionaries: std::collections::BTreeSet<_> = c.mappings.values().flatten().copied().collect();
            for dictionary in dictionaries {
                push(out, me, ObjectAddress::new(ObjClass::TsDictionary, dictionary), DepType::Normal);
            }
            if c.parser >= pgarbor_common::FIRST_NORMAL_OID {
                push(out, me, ObjectAddress::new(ObjClass::TsParser, c.parser), DepType::Normal);
            }
        }
        ExtObject::TsDict(d) => {
            let me = ObjectAddress::new(ObjClass::TsDictionary, d.oid);
            push(out, me, ObjectAddress::namespace(d.namespace), DepType::Normal);
            if d.template >= pgarbor_common::FIRST_NORMAL_OID {
                push(out, me, ObjectAddress::new(ObjClass::TsTemplate, d.template), DepType::Normal);
            }
        }
        ExtObject::TsParser(p) => {
            let me = ObjectAddress::new(ObjClass::TsParser, p.oid);
            push(out, me, ObjectAddress::namespace(p.namespace), DepType::Normal);
        }
        ExtObject::TsTemplate(t) => {
            let me = ObjectAddress::new(ObjClass::TsTemplate, t.oid);
            push(out, me, ObjectAddress::namespace(t.namespace), DepType::Normal);
        }
        ExtObject::Statistic(s) => {
            let me = ObjectAddress::new(ObjClass::Statistic, s.oid);
            for key in &s.keys {
                push(out, me, ObjectAddress::column(s.relation, *key), DepType::Auto);
            }
            // PG `CreateStatistics`: with expressions only, the object also hangs off the table itself.
            if s.keys.is_empty() {
                push(out, me, ObjectAddress::relation(s.relation), DepType::Auto);
            }
            for d in s.exprs.iter().flat_map(|e| &e.depends_on) {
                let own = d.class == ObjClass::Relation && d.oid == s.relation;
                push(out, me, *d, if own { DepType::Auto } else { DepType::Normal });
            }
            push(out, me, ObjectAddress::namespace(s.namespace), DepType::Normal);
        }
        // `derive_language` covers the builtin languages too.
        ExtObject::Language(_) => {}
        ExtObject::Transform(t) => {
            let me = ObjectAddress::new(ObjClass::Transform, t.oid);
            push(out, me, ObjectAddress::new(ObjClass::Language, t.language), DepType::Normal);
            push(out, me, ObjectAddress::type_(t.type_oid), DepType::Normal);
            for f in [t.from_sql, t.to_sql] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
        }
        ExtObject::Extension(x) => {
            let me = ObjectAddress::new(ObjClass::Extension, x.oid);
            push(out, me, ObjectAddress::namespace(x.namespace), DepType::Normal);
            for r in &x.requires {
                push(out, me, ObjectAddress::new(ObjClass::Extension, *r), DepType::Normal);
            }
            for m in &x.members {
                push(out, *m, me, DepType::Extension);
            }
            for m in &x.auto_dependents {
                push(out, *m, me, DepType::AutoExtension);
            }
        }
    }
}
