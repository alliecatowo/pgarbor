//! Dependency-closure DROP planner (`findDependentObjects` / `reportDependentObjects`).
use super::*;

// PG `DEPFLAG_*`.
const F_ORIGINAL: u32 = 0x0001;
const F_NORMAL: u32 = 0x0002;
const F_AUTO: u32 = 0x0004;
const F_INTERNAL: u32 = 0x0008;
const F_PARTITION: u32 = 0x0010;
const F_EXTENSION: u32 = 0x0020;
const F_REVERSE: u32 = 0x0040;
const F_IS_PART: u32 = 0x0080;
const F_SUBOBJECT: u32 = 0x0100;

/// Recursion limit (PG: `check_stack_depth`).
const MAX_DEPTH: usize = 2000;

/// Per-object bookkeeping of the target list (PG `ObjectAddressExtra`).
#[derive(Clone, Copy, Debug)]
struct Extra {
    flags: u32,
    /// The object we recursed from when the object was first reached (printed in RESTRICT lines).
    dependee: Option<ObjectAddress>,
}

/// One level of the visiting stack (PG `ObjectAddressStack`).
#[derive(Clone, Copy, Debug)]
struct Frame {
    addr: ObjectAddress,
    flags: u32,
}

/// PG `object_address_present`: a whole-object entry covers its sub-objects.
fn address_present(object: &ObjectAddress, addrs: &[ObjectAddress]) -> bool {
    addrs.iter().any(|t| object.class == t.class && object.oid == t.oid && (object.sub_id == t.sub_id || t.sub_id == 0))
}

/// PG `object_address_present_add_flags` over the target list.
fn present_add_flags(object: &ObjectAddress, flags: u32, list: &mut [(ObjectAddress, Extra)]) -> bool {
    let mut result = false;
    for (t, extra) in list.iter_mut().rev() {
        if object.class == t.class && object.oid == t.oid {
            if object.sub_id == t.sub_id {
                extra.flags |= flags;
                result = true;
            } else if t.sub_id == 0 {
                // A column of an already scheduled whole object: nothing more to do.
                result = true;
            } else if object.sub_id == 0 && flags != 0 {
                // Whole object after one of its columns: mark the column entry as a sub-object.
                extra.flags |= flags | F_SUBOBJECT;
            }
        }
    }
    result
}

/// PG `stack_address_present_add_flags`.
fn stack_present_add_flags(object: &ObjectAddress, flags: u32, stack: &mut [Frame]) -> bool {
    let mut result = false;
    for f in stack.iter_mut().rev() {
        if object.class == f.addr.class && object.oid == f.addr.oid {
            if object.sub_id == f.addr.sub_id {
                f.flags |= flags;
                result = true;
            } else if f.addr.sub_id == 0 {
                result = true;
            } else if object.sub_id == 0 && flags != 0 {
                f.flags |= flags | F_SUBOBJECT;
            }
        }
    }
    result
}

struct Planner<'a> {
    env: &'a CatalogEnv,
    snap: &'a CatalogSnapshot,
    graph: &'a DepGraph,
    pending: &'a [ObjectAddress],
    /// PG `targetObjects`: deletion order (dependents first).
    list: Vec<(ObjectAddress, Extra)>,
}

impl<'a> Planner<'a> {
    /// PG `findDependentObjects`.
    fn find(&mut self, object: ObjectAddress, objflags: u32, stack: &mut Vec<Frame>) -> Result<()> {
        let mut objflags = objflags;
        if stack_present_add_flags(&object, objflags, stack) {
            return Ok(());
        }
        if stack.len() > MAX_DEPTH {
            return Err(PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").with_hint(
                "Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate.",
            ));
        }
        if present_add_flags(&object, objflags, &mut self.list) {
            return Ok(());
        }
        if object.is_pinned() {
            return Err(errors::required_by_system(&describe_drop_target(self.env, &object)?));
        }

        let graph = self.graph;
        let snap = self.snap;

        // What this object depends on (its "owners" matter).
        let mut refs: Vec<(ObjectAddress, DepType)> =
            graph.references_of(&object).iter().map(|e| (e.referenced, e.deptype)).collect();
        if object.sub_id == 0 && object.class == ObjClass::Relation
            && let Some(r) = snap.relation(object.oid) {
                for c in &r.columns {
                    for e in graph.references_of(&ObjectAddress::column(object.oid, c.attnum)) {
                        refs.push((e.referenced, e.deptype));
                    }
                }
            }

        let mut owning: Option<ObjectAddress> = None;
        let mut partition_object: Option<ObjectAddress> = None;
        for (other, deptype) in refs {
            if other.class == object.class && other.oid == object.oid && object.sub_id == 0 {
                continue;
            }
            match deptype {
                DepType::Normal | DepType::Auto | DepType::AutoExtension => {}
                DepType::Extension | DepType::Internal => {
                    if stack.is_empty() {
                        if address_present(&other, self.pending) {
                            // The owner is also a target: it will drag this object along.
                            return Ok(());
                        }
                        if owning.is_none() || deptype == DepType::Extension {
                            owning = Some(other);
                        }
                        continue;
                    }
                    if stack_present_add_flags(&other, 0, stack) {
                        continue;
                    }
                    // Not recursing from the owner: delete the owner instead. A row type that goes with
                    // its extension takes its composite type along.
                    self.find(other, F_REVERSE | (objflags & F_EXTENSION), stack)?;
                    if !present_add_flags(&object, objflags, &mut self.list) {
                        return Err(PgError::internal(format!(
                            "deletion of owning object {} failed to delete {}",
                            describe_drop_target(self.env, &other)?,
                            describe_drop_target(self.env, &object)?
                        )));
                    }
                    return Ok(());
                }
                DepType::PartitionPri => {
                    objflags |= F_IS_PART;
                    partition_object = Some(other);
                }
                DepType::PartitionSec => {
                    if objflags & F_IS_PART == 0 {
                        partition_object = Some(other);
                    }
                    objflags |= F_IS_PART;
                }
            }
        }

        if let Some(owner) = owning {
            let shown = partition_object.unwrap_or(owner);
            return Err(errors::required_by(
                &describe_drop_target(self.env, &object)?,
                &describe_drop_target(self.env, &shown)?,
            ));
        }

        // Direct dependents (of the object and, for a whole relation, of its columns).
        let edges: Vec<&DepEntry> = if object.sub_id != 0 || object.class != ObjClass::Relation {
            graph.dependents_of(&object)
        } else {
            graph.dependents_of_object_and_columns(snap, &object)
        };
        let mut deps: Vec<(ObjectAddress, u32)> = Vec::with_capacity(edges.len());
        for e in edges {
            let d = e.dependent;
            if d.class == object.class && d.oid == object.oid && object.sub_id == 0 {
                continue;
            }
            let sub = match e.deptype {
                DepType::Normal => F_NORMAL,
                DepType::Auto | DepType::AutoExtension => F_AUTO,
                DepType::Internal => F_INTERNAL,
                DepType::PartitionPri | DepType::PartitionSec => F_PARTITION,
                DepType::Extension => F_EXTENSION,
            };
            deps.push((d, sub));
        }
        // PG `object_address_comparator`: OID descending, then catalog, then sub-id (unsigned).
        deps.sort_by(|a, b| {
            b.0.oid
                .cmp(&a.0.oid)
                .then(a.0.class.classid().cmp(&b.0.class.classid()))
                .then((a.0.sub_id as u32).cmp(&(b.0.sub_id as u32)))
        });

        stack.push(Frame { addr: object, flags: objflags });
        for (d, sub) in deps {
            self.find(d, sub, stack)?;
        }
        let flags = stack.pop().map(|f| f.flags).unwrap_or(objflags);
        let dependee = if flags & F_IS_PART != 0 { partition_object } else { stack.last().map(|f| f.addr) };
        self.list.push((object, Extra { flags, dependee }));
        Ok(())
    }
}

/// `plan_drop` over an explicit graph (unit tests inject hand-built edges).
/// The address by which dependency messages name an object. PG drops a composite type through its pg_type
/// address (`type fc`), so a composite relation is described by its rowtype; the relation is still what gets
/// removed.
fn shown_address(env: &CatalogEnv, addr: &ObjectAddress) -> ObjectAddress {
    match env.snapshot().relation(addr.oid).filter(|_| addr.class == ObjClass::Relation && addr.sub_id == 0) {
        Some(rel) if rel.kind == RelKind::CompositeType && rel.rowtype != 0 => ObjectAddress::type_(rel.rowtype),
        _ => *addr,
    }
}

fn describe_drop_target(env: &CatalogEnv, addr: &ObjectAddress) -> Result<String> {
    describe_existing(env, &shown_address(env, addr))
}

pub(super) fn plan_with_graph(
    env: &CatalogEnv,
    graph: &DepGraph,
    targets: &[ObjectAddress],
    behavior: DropBehavior,
) -> Result<DropPlan> {
    // A target that does not exist is XX000 `cache lookup failed`.
    for t in targets {
        describe_existing(env, t)?;
    }
    let mut p = Planner { env, snap: env.snapshot(), graph, pending: targets, list: Vec::new() };
    let mut stack: Vec<Frame> = Vec::new();
    for t in targets {
        p.find(*t, F_ORIGINAL, &mut stack)?;
        stack.clear();
    }

    // PG `reportDependentObjects`.
    for (obj, ex) in &p.list {
        if ex.flags & F_IS_PART != 0 && ex.flags & F_PARTITION == 0 {
            let other = match ex.dependee {
                Some(d) => describe_drop_target(env, &d)?,
                None => String::new(),
            };
            return Err(errors::required_by(&describe_drop_target(env, obj)?, &other));
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let mut descs: Vec<String> = Vec::new();
    let mut ok = true;
    for (obj, ex) in p.list.iter().rev() {
        if ex.flags & (F_ORIGINAL | F_SUBOBJECT) != 0 {
            continue;
        }
        let Some(desc) = describe(env, &shown_address(env, obj))? else { continue };
        if ex.flags & (F_AUTO | F_INTERNAL | F_PARTITION | F_EXTENSION) != 0 {
            continue;
        }
        match behavior {
            DropBehavior::Restrict => {
                ok = false;
                if let Some(dep) = ex.dependee
                    && let Some(other) = describe(env, &shown_address(env, &dep))? {
                        lines.push(format!("{desc} depends on {other}"));
                    }
            }
            DropBehavior::Cascade => descs.push(desc),
        }
    }
    if !ok {
        let mut e = errors::dependent_objects_still_exist(&describe_drop_target(env, &targets[0])?, &lines);
        if targets.len() != 1 {
            e.message = "cannot drop desired object(s) because other objects depend on them".to_string();
        }
        return Err(e);
    }
    let mut plan = DropPlan::default();
    if let Some(n) = errors::drop_cascades_notice(&descs) {
        plan.notices.push(n);
    }
    plan.items = p
        .list
        .iter()
        .map(|(a, ex)| DropItem {
            address: *a,
            explicit: targets.contains(a),
            normal: ex.flags & (F_NORMAL | F_REVERSE) != 0,
        })
        .collect();
    Ok(plan)
}
