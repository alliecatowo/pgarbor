use super::*;

pub(super) fn assign_placeholder(inner: &mut GucInner, name: &str, value: String, scope: GucScope) {
    let key = name.to_ascii_lowercase();
    let slot = inner.placeholders.entry(key.clone()).or_default();
    let prior = (slot.value.clone(), GucSource::Session);
    if record_assignment(&mut inner.saved, inner.levels.len(), key, prior, scope) {
        slot.value = value;
        inner.generation = inner.generation.wrapping_add(1);
    }
}

pub(super) fn unrecognized(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("unrecognized configuration parameter \"{name}\""))
}

/// O(1) slot index lookup (zero allocation when `name` is already lowercase ASCII).
pub(super) fn lookup_opt(name: &str) -> Option<usize> {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static SLOT_INDEX: OnceLock<HashMap<String, usize>> = OnceLock::new();
    let map = SLOT_INDEX.get_or_init(|| {
        crate::guc_def::GUC_DEFS
            .iter()
            .chain(crate::guc_def::HIDDEN_DEFS.iter())
            .enumerate()
            .map(|(idx, def)| (def.name.to_ascii_lowercase(), idx))
            .collect()
    });
    if name.bytes().all(|b| !b.is_ascii_uppercase()) {
        map.get(name).copied()
    } else {
        map.get(&name.to_ascii_lowercase()).copied()
    }
}

/// Slot index of a parameter (case-insensitive name, hidden parameters included).
pub(super) fn lookup(inner: &GucInner, name: &str) -> Result<usize> {
    let idx = lookup_opt(name).ok_or_else(|| unrecognized(name))?;
    if idx < inner.slots.len() {
        Ok(idx)
    } else {
        Err(PgError::internal(format!("no GUC slot for \"{name}\"")))
    }
}

pub(super) fn refresh_codec_if_encoding(inner: &mut GucInner, idx: usize) {
    let name = inner.slots[idx].def.name;
    if name == "client_encoding" {
        if let Some(id) = encoding::encoding_id(&inner.slots[idx].value) {
            inner.cached_codec.client = id;
        }
    } else if name == "server_encoding"
        && let Some(id) = encoding::encoding_id(&inner.slots[idx].value) {
            inner.cached_codec.server = id;
        }
}

pub(super) fn is_hidden(def: &GucDef) -> bool {
    HIDDEN_DEFS.iter().any(|h| h.name == def.name)
}

pub(super) fn name_cmp(a: &str, b: &str) -> Ordering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

// ---------------------------------------------------------------------------------------------
// Stack maintenance
// ---------------------------------------------------------------------------------------------

/// Store a value in a slot, queueing a ParameterStatus change when a reported parameter changes.
pub(super) fn put(inner: &mut GucInner, idx: usize, value: String, source: GucSource) {
    let slot = &mut inner.slots[idx];
    if slot.value != value && slot.def.report {
        inner.reported.push((slot.def.name.to_string(), value.clone()));
    }
    slot.value = value;
    refresh_codec_if_encoding(inner, idx);
    set_source(inner, idx, source);
}

pub(super) fn set_source(inner: &mut GucInner, idx: usize, source: GucSource) {
    inner.slots[idx].source = source;
    if source == GucSource::Default {
        inner.nondefault.retain(|i| *i != idx);
    } else if !inner.nondefault.contains(&idx) {
        inner.nondefault.push(idx);
    }
    inner.generation = inner.generation.wrapping_add(1);
}

/// The value is the built-in default, whatever its source.
pub(super) fn has_boot_value(slot: &GucSlot) -> bool {
    match slot.def.vartype {
        GucType::Int => guc_value::normalize(slot.def, slot.def.boot_val).is_ok_and(|boot| boot == slot.value),
        GucType::Real => match (slot.def.boot_val.parse::<f64>(), slot.value.parse::<f64>()) {
            (Ok(boot), Ok(value)) => boot == value,
            _ => guc_value::normalize(slot.def, slot.def.boot_val).is_ok_and(|boot| boot == slot.value),
        },
        _ => slot.def.boot_val == slot.value,
    }
}

/// Parameters that influence planning (PG flag `GUC_EXPLAIN`), sorted.
pub(super) const EXPLAIN_PARAMETERS: &[&str] = &[
    "constraint_exclusion",
    "cpu_index_tuple_cost",
    "cpu_operator_cost",
    "cpu_tuple_cost",
    "cursor_tuple_fraction",
    "debug_parallel_query",
    "effective_cache_size",
    "effective_io_concurrency",
    "enable_async_append",
    "enable_bitmapscan",
    "enable_distinct_reordering",
    "enable_gathermerge",
    "enable_group_by_reordering",
    "enable_hashagg",
    "enable_hashjoin",
    "enable_incremental_sort",
    "enable_indexonlyscan",
    "enable_indexscan",
    "enable_material",
    "enable_memoize",
    "enable_mergejoin",
    "enable_nestloop",
    "enable_parallel_append",
    "enable_parallel_hash",
    "enable_partition_pruning",
    "enable_partitionwise_aggregate",
    "enable_partitionwise_join",
    "enable_presorted_aggregate",
    "enable_self_join_elimination",
    "enable_seqscan",
    "enable_sort",
    "enable_tidscan",
    "from_collapse_limit",
    "geqo",
    "geqo_effort",
    "geqo_generations",
    "geqo_pool_size",
    "geqo_seed",
    "geqo_selection_bias",
    "geqo_threshold",
    "hash_mem_multiplier",
    "jit",
    "jit_above_cost",
    "jit_inline_above_cost",
    "jit_optimize_above_cost",
    "join_collapse_limit",
    "maintenance_io_concurrency",
    "max_parallel_workers",
    "max_parallel_workers_per_gather",
    "min_parallel_index_scan_size",
    "min_parallel_table_scan_size",
    "parallel_leader_participation",
    "parallel_setup_cost",
    "parallel_tuple_cost",
    "plan_cache_mode",
    "random_page_cost",
    "recursive_worktable_factor",
    "search_path",
    "seq_page_cost",
    "temp_buffers",
    "work_mem",
];

/// Undo one saved entry: the slot gets back its prior value and source.
pub(super) fn restore(inner: &mut GucInner, entry: GucSaved) -> Result<()> {
    restore_value(inner, &entry.name, entry.value, entry.source)
}

pub(super) fn restore_value(inner: &mut GucInner, name: &str, value: String, source: GucSource) -> Result<()> {
    if let Some(slot) = inner.placeholders.get_mut(name) {
        slot.value = value;
        inner.generation = inner.generation.wrapping_add(1);
    } else {
        let idx = lookup(inner, name)?;
        put(inner, idx, value, source);
    }
    Ok(())
}

/// Level index of the most recent savepoint called `name` (>= 1; the transaction level is never named).
pub(super) fn savepoint_index(inner: &GucInner, name: &str) -> Result<usize> {
    inner
        .levels
        .iter()
        .rposition(|l| l.as_deref() == Some(name))
        .filter(|&i| i >= 1)
        .ok_or_else(|| PgError::new(INVALID_SAVEPOINT, format!("savepoint \"{name}\" does not exist")))
}

/// Record and apply an assignment at the current level (PG `set_config_option` + `push_old_value`).
/// Outside any transaction a session assignment is permanent; `SET LOCAL` has no lasting effect.
pub(super) fn assign(inner: &mut GucInner, idx: usize, value: String, source: GucSource, scope: GucScope) {
    let slot = &inner.slots[idx];
    // `seed` only acts: nothing is stored, so there is nothing to roll back either.
    if slot.def.name == "seed" {
        inner.pending_seed = value.parse().ok();
        return;
    }
    let prior = (slot.value.clone(), slot.source);
    if record_assignment(&mut inner.saved, inner.levels.len(), slot.def.name.to_string(), prior, scope) {
        put(inner, idx, value, source);
    }
}

/// Save the prior value for rollback. A local assignment outside a transaction is a no-op.
pub(super) fn record_assignment(saved: &mut Vec<GucSaved>, level: usize, name: String, prior: (String, GucSource), scope: GucScope) -> bool {
    if level > 0 {
        let found = saved.iter().position(|e| e.level == level && e.name == name);
        match (found, scope) {
            (Some(i), GucScope::Session) => {
                // Session value wins over an earlier SET LOCAL at this level: commit keeps it.
                let e = &mut saved[i];
                e.local = false;
                e.masked = None;
            }
            (Some(i), GucScope::Local) => {
                // First SET LOCAL after a SET masks the session value; later ones change nothing.
                let e = &mut saved[i];
                if !e.local {
                    e.local = true;
                    e.masked = Some(prior);
                }
            }
            (None, GucScope::Session) => {
                saved.push(GucSaved { name, value: prior.0, source: prior.1, level, local: false, masked: None });
            }
            (None, GucScope::Local) => {
                saved.push(GucSaved { name, value: prior.0, source: prior.1, level, local: true, masked: None });
            }
        }
    } else if scope == GucScope::Local {
        return false;
    }
    true
}

/// Undo every entry at `level` or above (ROLLBACK TO), newest first.
pub(super) fn undo_from(inner: &mut GucInner, level: usize) -> Result<()> {
    let all = std::mem::take(&mut inner.saved);
    let (undo, keep): (Vec<GucSaved>, Vec<GucSaved>) = all.into_iter().partition(|e| e.level >= level);
    inner.saved = keep;
    for entry in undo.into_iter().rev() {
        restore(inner, entry)?;
    }
    Ok(())
}

/// Merge the entries of `level` into its parent level (RELEASE, and COMMIT of open subtransactions).
pub(super) fn merge_level(inner: &mut GucInner, level: usize) {
    let all = std::mem::take(&mut inner.saved);
    let (children, mut rest): (Vec<GucSaved>, Vec<GucSaved>) = all.into_iter().partition(|e| e.level == level);
    let parent_level = level - 1;
    for child in children {
        let found = rest.iter().position(|e| e.level == parent_level && e.name == child.name);
        match found {
            Some(i) => {
                let merged = merge_entries(&rest[i], child);
                rest[i] = merged;
            }
            None => {
                let mut moved = child;
                moved.level = parent_level;
                rest.push(moved);
            }
        }
    }
    inner.saved = rest;
}

/// Combine a child-level entry into the parent-level entry for the same variable. The prior value
/// is the parent's; the resulting commit behaviour follows the newest session value.
pub(super) fn merge_entries(parent: &GucSaved, child: GucSaved) -> GucSaved {
    let (local, masked) = if !child.local {
        (false, None)
    } else if let Some(m) = child.masked.clone() {
        (true, Some(m))
    } else if parent.local {
        (true, parent.masked.clone())
    } else {
        (true, Some((child.value.clone(), child.source)))
    };
    GucSaved {
        name: parent.name.clone(),
        value: parent.value.clone(),
        source: parent.source,
        level: parent.level,
        local,
        masked,
    }
}

// ---------------------------------------------------------------------------------------------
// Row builders
// ---------------------------------------------------------------------------------------------

/// Integer parameters are reported in base units (`pg_settings.setting`), others as stored.
fn base_text(def: &GucDef, text: &str) -> String {
    if def.vartype == GucType::Int
        && let Ok(v) = guc_value::parse_int(def, text) {
            return v.to_string();
        }
    text.to_string()
}

fn opt_text(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn context_str(context: GucContext) -> &'static str {
    match context {
        GucContext::Internal => "internal",
        GucContext::Postmaster => "postmaster",
        GucContext::Sighup => "sighup",
        GucContext::SuperuserBackend => "superuser-backend",
        GucContext::Backend => "backend",
        GucContext::Superuser => "superuser",
        GucContext::User => "user",
    }
}

fn vartype_str(vartype: GucType) -> &'static str {
    match vartype {
        GucType::Bool => "bool",
        GucType::Int => "integer",
        GucType::Real => "real",
        GucType::String => "string",
        GucType::Enum => "enum",
    }
}

/// `archive_mode` is `on` or `always` (PG `XLogArchivingActive`).
pub(super) fn archive_active(slots: &[GucSlot]) -> bool {
    slots
        .iter()
        .find(|s| s.def.name == "archive_mode")
        .is_some_and(|s| matches!(s.value.as_str(), "on" | "always"))
}

/// The SHOW form of a slot: the stored value, except where PostgreSQL's show hook changes it.
pub(super) fn display_value(slots: &[GucSlot], slot: &GucSlot) -> String {
    match guc_value::show_hook(slot.def) {
        Some(guc_value::ShowHook::ArchiveCommand) if !archive_active(slots) => "(disabled)".to_string(),
        _ => slot.value.clone(),
    }
}

/// A value as `pg_settings` reports it: integers in base units, reals with a unit in that unit.
fn raw_text(def: &GucDef, text: &str) -> String {
    if def.vartype == GucType::Real && !def.unit.is_empty()
        && let Ok(v) = guc_value::parse_real(def, text) {
            return guc_value::format_g(v);
        }
    base_text(def, text)
}

pub(super) fn setting_row(slot: &GucSlot, archive_off: bool) -> SettingRow {
    let def = slot.def;
    let setting = match guc_value::show_hook(def) {
        // The octal value is the setting, and pg_settings shows it in the same form as SHOW.
        Some(guc_value::ShowHook::Octal) => slot.value.clone(),
        Some(guc_value::ShowHook::ArchiveCommand) if archive_off => "(disabled)".to_string(),
        _ => raw_text(def, &slot.value),
    };
    SettingRow {
        name: def.name.to_string(),
        setting: Some(setting),
        unit: opt_text(def.unit),
        category: def.category.to_string(),
        short_desc: def.short_desc.to_string(),
        extra_desc: opt_text(def.extra_desc),
        context: context_str(def.context).to_string(),
        vartype: vartype_str(def.vartype).to_string(),
        source: slot.source.as_str().to_string(),
        min_val: opt_text(def.min_val),
        max_val: opt_text(def.max_val),
        enumvals: if def.vartype == GucType::Enum {
            Some(def.enumvals.iter().map(|s| s.to_string()).collect())
        } else {
            None
        },
        boot_val: Some(raw_text(def, def.boot_val)),
        reset_val: Some(raw_text(def, &slot.reset_val)),
        sourcefile: None,
        sourceline: None,
        pending_restart: false,
    }
}
