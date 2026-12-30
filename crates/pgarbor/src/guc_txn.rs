use super::*;

impl GucTable {
    /// Open the transaction level (BEGIN / implicit transaction start). Idempotent per transaction.
    pub fn at_txn_start(&self) -> Result<()> {
        let mut inner = self.inner.borrow_mut();
        if inner.levels.is_empty() {
            inner.levels.push(None);
        }
        Ok(())
    }

    /// Transaction end: commit keeps session assignments and drops SET LOCAL ones; abort restores
    /// everything saved. Queues ParameterStatus changes for reported parameters whose value changed.
    pub fn at_txn_end(&self, commit: bool) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        if commit {
            // Subtransactions still open are released first (PG COMMIT releases them all).
            while inner.levels.len() > 1 {
                let level = inner.levels.len();
                merge_level(inner, level);
                inner.levels.pop();
            }
            let entries = std::mem::take(&mut inner.saved);
            for entry in entries {
                if !entry.local {
                    continue;
                }
                let (value, source) = match entry.masked {
                    Some(masked) => masked,
                    None => (entry.value, entry.source),
                };
                restore_value(inner, &entry.name, value, source)?;
            }
        } else {
            let entries = std::mem::take(&mut inner.saved);
            for entry in entries.into_iter().rev() {
                restore(inner, entry)?;
            }
        }
        inner.levels.clear();
        inner.saved.clear();
        Ok(())
    }

    /// SAVEPOINT: open a sub-level.
    pub fn at_savepoint(&self, name: &str) -> Result<()> {
        let mut inner = self.inner.borrow_mut();
        if inner.levels.is_empty() {
            inner.levels.push(None);
        }
        inner.levels.push(Some(name.to_string()));
        Ok(())
    }

    /// ROLLBACK TO SAVEPOINT: undo changes of the named level and everything above; the level stays
    /// open (PG restarts the subtransaction).
    pub fn at_rollback_to(&self, name: &str) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let pos = savepoint_index(inner, name)?;
        undo_from(inner, pos + 1)?;
        inner.levels.truncate(pos + 1);
        Ok(())
    }

    /// A statement failed in a transaction block: undo the changes of the innermost level, which stays open
    /// for ROLLBACK or ROLLBACK TO.
    pub fn at_statement_error(&self) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let level = inner.levels.len();
        if level == 0 {
            return Ok(());
        }
        undo_from(inner, level)
    }

    /// RELEASE SAVEPOINT: merge the level into its parent.
    pub fn at_release(&self, name: &str) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let pos = savepoint_index(inner, name)?;
        // RELEASE of an outer savepoint also releases every savepoint opened after it.
        while inner.levels.len() > pos {
            let level = inner.levels.len();
            merge_level(inner, level);
            inner.levels.pop();
        }
        Ok(())
    }

    /// Drain the queued ParameterStatus changes (module docs).
    pub fn take_reported_changes(&self) -> Vec<(String, String)> {
        let raw = std::mem::take(&mut self.inner.borrow_mut().reported);
        // One entry per name, keeping the last value, ordered by the position of that last change.
        let mut out: Vec<(String, String)> = Vec::with_capacity(raw.len());
        for (name, value) in raw.into_iter().rev() {
            if !out.iter().any(|(n, _)| *n == name) {
                out.push((name, value));
            }
        }
        out.reverse();
        out
    }

    /// Overwrite a value without validation or stack effects (session layer for `session_authorization`
    /// / `role` / `is_superuser` after it validated the role). Queues a report if `report`.
    pub fn force_value(&self, name: &str, value: &str) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let idx = lookup(inner, name)?;
        put(inner, idx, value.to_string(), GucSource::Session);
        if name == "is_superuser" {
            // PG `superuser()` follows the current role (SET ROLE / SET SESSION AUTHORIZATION).
            inner.rights = ParameterRights { superuser: value == "on", granted: Vec::new() };
        }
        Ok(())
    }

    /// How text goes between the client and the database.
    pub fn text_codec(&self) -> Result<TextCodec> {
        Ok(self.inner.borrow().cached_codec)
    }

    /// The ParameterStatus set for a new connection, in `STARTUP_REPORT_ORDER`.
    pub fn startup_report(&self) -> Result<Vec<(String, String)>> {
        let inner = self.inner.borrow();
        let mut out = Vec::with_capacity(STARTUP_REPORT_ORDER.len());
        for name in STARTUP_REPORT_ORDER {
            let idx = lookup(&inner, name)?;
            let slot = &inner.slots[idx];
            out.push((slot.def.name.to_string(), slot.value.clone()));
        }
        Ok(out)
    }
}

impl pgarbor_exec::GucAccess for GucTable {
    fn explain_settings(&self) -> Result<Vec<(String, String)>> {
        let inner = self.inner.borrow();
        Ok(inner
            .nondefault
            .iter()
            .map(|idx| &inner.slots[*idx])
            .filter(|s| EXPLAIN_PARAMETERS.binary_search(&s.def.name).is_ok() && !has_boot_value(s))
            .map(|s| (s.def.name.to_string(), s.value.clone()))
            .collect())
    }

    fn take_seed(&self) -> Option<f64> {
        GucTable::take_seed(self)
    }

    fn held_memory(&self) -> (u64, u64) {
        let inner = self.inner.borrow();
        let slots = inner.slots.capacity() * std::mem::size_of::<GucSlot>();
        let values = inner.slots.iter().map(|s| s.value.capacity()).filter(|c| *c > 0);
        let (bytes, blocks) = values.fold((slots, 1u64), |(bytes, blocks), c| (bytes + c, blocks + 1));
        (bytes as u64, blocks)
    }

    fn temp_buffers_used(&self) {
        self.inner.borrow_mut().temp_buffers_used = true;
    }

    fn set_role(&self, name: &str, role_oid: Oid, is_superuser: bool, is_local: bool) -> Result<()> {
        let scope = if is_local { GucScope::Local } else { GucScope::Session };
        self.set_text("role", name, scope)?;
        self.set_internal("role_oid", &role_oid.to_string(), scope)?;
        // On the stack too, so an unwind inside the statement restores it with the role.
        self.set_internal("is_superuser", if is_superuser { "on" } else { "off" }, scope)
    }
    fn set_session_authorization(
        &self,
        name: &str,
        session_oid: Oid,
        role: &str,
        role_oid: Oid,
        is_superuser: bool,
        is_local: bool,
    ) -> Result<()> {
        let scope = if is_local { GucScope::Local } else { GucScope::Session };
        self.set_text("session_authorization", name, scope)?;
        self.set_internal("session_authorization_oid", &session_oid.to_string(), scope)?;
        self.set_text("role", role, scope)?;
        self.set_internal("role_oid", &role_oid.to_string(), scope)?;
        self.set_internal("is_superuser", if is_superuser { "on" } else { "off" }, scope)
    }
    fn set_resolved(&self, name: &str, value: &str, is_local: bool) -> Result<()> {
        self.set_internal(name, value, if is_local { GucScope::Local } else { GucScope::Session })
    }
    fn set_outlives_local(&self, name: &str) -> bool {
        // A plain SET entry at the current level (PG: a session value, not GUC_SET_LOCAL) replaced the
        // local one, so it is what stays in force.
        let inner = self.inner.borrow();
        let level = inner.levels.len();
        inner.saved.iter().any(|e| e.level == level && !e.local && e.name.eq_ignore_ascii_case(name))
    }
    fn reset_to_default(&self, name: &str, is_local: bool) -> Result<()> {
        self.reset(name, if is_local { GucScope::Local } else { GucScope::Session }).map(|_| ())
    }
    fn reset_all(&self) -> Result<()> {
        GucTable::reset_all(self)
    }
    fn show_all(&self) -> Result<Vec<(String, String, String)>> {
        GucTable::show_all(self)
    }
    fn reset_value(&self, name: &str) -> Option<String> {
        let inner = self.inner.borrow();
        lookup(&inner, name).ok().map(|i| inner.slots[i].reset_val.clone())
    }
    fn transaction_boundary(&self, committed: bool) -> Result<pgarbor_core::types::TxnOptions> {
        self.at_txn_end(committed)?;
        self.at_txn_start()?;
        crate::guc_derive::txn_defaults(self)
    }
    fn push_nest(&self) -> Result<()> {
        self.at_savepoint(NEST_LEVEL)
    }
    fn release_nest(&self) -> Result<()> {
        self.at_release(NEST_LEVEL)
    }
    fn pop_nest(&self) -> Result<()> {
        self.at_rollback_to(NEST_LEVEL)?;
        self.at_release(NEST_LEVEL)
    }
    fn get(&self, name: &str) -> Option<String> {
        self.show(name).ok()
    }
    fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String> {
        if name.eq_ignore_ascii_case("role") || name.eq_ignore_ascii_case("session_authorization") {
            return Err(PgError::internal(format!("\"{name}\" set without a membership check")));
        }
        self.set_text(name, value, if is_local { GucScope::Local } else { GucScope::Session })
    }
    fn session_overrides(&self) -> Vec<(String, String)> {
        let inner = self.inner.borrow();
        let own = |name: &str| matches!(name, "role" | "session_authorization") || name.starts_with("transaction_") || name.starts_with("default_transaction_");
        let changed = inner.slots.iter().filter(|s| {
            !matches!(s.source, GucSource::Default) && matches!(s.def.context, GucContext::User) && !own(s.def.name)
        });
        let mut out: Vec<(String, String)> = changed.map(|s| (s.def.name.to_string(), s.value.clone())).collect();
        out.extend(inner.placeholders.iter().map(|(name, p)| (name.clone(), p.value.clone())));
        out
    }
    fn settings(&self) -> Result<Vec<SettingRow>> {
        self.setting_rows()
    }
    fn routine_setting(&self, name: &str, values: &[String]) -> Result<String> {
        let guard = self.inner.borrow();
        let inner: &GucInner = &guard;
        if is_placeholder_name(name) {
            check_stored_custom_name(inner, name)?;
            let [value] = values else {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("SET {name} takes only one argument")));
            };
            return Ok(format!("{name}={value}"));
        }
        let idx = lookup(inner, name)?;
        let def = inner.slots[idx].def;
        check_settable(inner, def, false)?;
        let text = guc_value::join_set_values(def, values)?;
        validate_value(inner, idx, &text)?;
        Ok(format!("{}={text}", def.name))
    }

    fn connection_value(&self, name: &str) -> Option<String> {
        let inner = self.inner.borrow();
        lookup(&inner, name).ok().map(|idx| inner.slots[idx].reset_val.clone())
    }

    fn check_reset(&self, name: &str) -> Result<()> {
        let guard = self.inner.borrow();
        let inner: &GucInner = &guard;
        if is_placeholder_name(name) {
            check_library_value(inner, name, None)?;
            return check_stored_custom_name(inner, name);
        }
        let idx = lookup(inner, name)?;
        check_settable(inner, inner.slots[idx].def, false)
    }

    fn check_parameter_name(&self, name: &str) -> Result<()> {
        if find_def(name).is_some() || is_old_name(name) {
            return Ok(());
        }
        if name.contains('.') { check_custom_name(name) } else { Err(unrecognized(name)) }
    }

    fn set_parameter_rights(&self, rights: ParameterRights) {
        self.inner.borrow_mut().rights = rights;
    }

    fn reserve_prefix(&self, prefix: &str) -> Vec<PgError> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let is_auto_explain = prefix.eq_ignore_ascii_case("auto_explain");
        if inner.reserved_prefixes.iter().any(|p| p.eq_ignore_ascii_case(prefix)) {
            return Vec::new();
        }
        inner.reserved_prefixes.push(prefix.to_string());
        let under = format!("{}.", prefix.to_ascii_lowercase());
        let removed: Vec<String> = inner.placeholders.keys().filter(|k| k.starts_with(&under) && !is_library_setting(k)).cloned().collect();
        inner.saved.retain(|e| !removed.contains(&e.name));
        let mut warnings: Vec<PgError> = removed
            .iter()
            .map(|name| {
                inner.placeholders.remove(name);
                inner.generation = inner.generation.wrapping_add(1);
                let mut warning = invalid_reserved_name(name);
                warning.message.push_str(", removing it");
                warning.with_severity(Severity::Warning).with_detail(format!("\"{prefix}\" is now a reserved prefix."))
            })
            .collect();
        if is_auto_explain {
            inner.auto_explain_loaded = true;
            for def in AUTO_EXPLAIN_DEFS {
                let boot = if matches!(def.vartype, GucType::Int | GucType::Real) {
                    guc_value::normalize(def, def.boot_val).unwrap_or_else(|_| def.boot_val.to_string())
                } else {
                    def.boot_val.to_string()
                };
                match inner.placeholders.get_mut(def.name) {
                    Some(existing) => match guc_value::normalize(def, &existing.value) {
                        Ok(normalized) => {
                            existing.value = normalized;
                            existing.reset = boot;
                        }
                        Err(err) => {
                            existing.value = boot.clone();
                            existing.reset = boot;
                            warnings.push(err.with_severity(Severity::Warning));
                        }
                    },
                    None => {
                        inner.placeholders.insert(
                            def.name.to_string(),
                            Placeholder { value: boot.clone(), reset: boot },
                        );
                    }
                }
            }
            inner.generation = inner.generation.wrapping_add(1);
        }
        warnings
    }

    fn define_placeholder(&self, name: &str) -> Result<()> {
        if is_placeholder_name(name) {
            let mut guard = self.inner.borrow_mut();
            let inner: &mut GucInner = &mut guard;
            check_new_custom_name(inner, name)?;
            inner.placeholders.entry(name.to_ascii_lowercase()).or_default();
            inner.generation = inner.generation.wrapping_add(1);
        }
        Ok(())
    }

    fn check_setting(&self, name: &str, value: &str) -> Result<()> {
        let guard = self.inner.borrow();
        let inner: &GucInner = &guard;
        if is_placeholder_name(name) {
            check_library_value(inner, name, Some(value))?;
            return check_stored_custom_name(inner, name);
        }
        let idx = lookup(inner, name)?;
        let def = inner.slots[idx].def;
        check_settable(inner, def, false)?;
        let text = guc_value::join_set_values(def, &[value.to_string()])?;
        validate_value(inner, idx, &text)?;
        Ok(())
    }

}
