use super::*;

impl GucTable {
    /// `SET [LOCAL] name = values...` (values already rendered, `SetValue::Values`). Returns the new
    /// stored value.
    pub fn set(&self, name: &str, values: &[String], scope: GucScope) -> Result<String> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        if is_placeholder_name(name) {
            check_new_custom_name(inner, name)?;
            let value = values.join(", ");
            check_library_value(inner, name, Some(&value))?;
            let value = normalize_library_value(inner.auto_explain_loaded, name, &value)?;
            assign_placeholder(inner, name, value.clone(), scope);
            return Ok(value);
        }
        let idx = lookup(inner, name)?;
        let def = inner.slots[idx].def;
        check_settable(inner, def, false)?;
        let text = guc_value::join_set_values(def, values)?;
        let value = validate_value(inner, idx, &text)?;
        check_temp_buffers(inner, idx, &value)?;
        check_log_stats(inner, idx, &value)?;
        assign(inner, idx, value.clone(), GucSource::Session, scope);
        Ok(value)
    }

    /// The `seed` assignment still waiting to reach the session PRNG, if any.
    pub(crate) fn take_seed(&self) -> Option<f64> {
        self.inner.borrow_mut().pending_seed.take()
    }

    /// `set_config()` and saved settings: `text` is the whole stored value (PG takes it verbatim), so
    /// a list such as `a, b` is not quoted as one element the way a `SET` value would be.
    pub(super) fn set_text(&self, name: &str, text: &str, scope: GucScope) -> Result<String> {
        if is_placeholder_name(name) {
            return self.set(name, &[text.to_string()], scope);
        }
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let idx = lookup(inner, name)?;
        let def = inner.slots[idx].def;
        check_settable(inner, def, false)?;
        let value = validate_value(inner, idx, text)?;
        check_temp_buffers(inner, idx, &value)?;
        check_log_stats(inner, idx, &value)?;
        assign(inner, idx, value.clone(), GucSource::Session, scope);
        Ok(if def.name == "seed" { inner.slots[idx].value.clone() } else { value })
    }

    /// Assignment of an `Internal` parameter by the session layer: no validation, but saved on the
    /// stack like `SET` so that transaction and savepoint ends restore it.
    pub(crate) fn set_internal(&self, name: &str, value: &str, scope: GucScope) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let idx = lookup(inner, name)?;
        assign(inner, idx, value.to_string(), GucSource::Session, scope);
        Ok(())
    }

    /// Give `name` its value for the whole connection: the current one and the one RESET returns to.
    pub(crate) fn set_connection_value(&self, name: &str, value: &str, source: GucSource) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let idx = lookup(inner, name)?;
        inner.slots[idx].reset_val = value.to_string();
        inner.slots[idx].reset_source = source;
        put(inner, idx, value.to_string(), source);
        Ok(())
    }

    /// RESET of a parameter the session keeps itself (no settable-context check).
    pub(crate) fn reset_internal(&self, name: &str, scope: GucScope) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        let idx = lookup(inner, name)?;
        let (value, source) = (inner.slots[idx].reset_val.clone(), inner.slots[idx].reset_source);
        assign(inner, idx, value, source, scope);
        Ok(())
    }

    /// `RESET name` / `SET name TO DEFAULT`.
    pub fn reset(&self, name: &str, scope: GucScope) -> Result<String> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        if is_placeholder_name(name) {
            check_new_custom_name(inner, name)?;
            check_library_value(inner, name, None)?;
            let value = inner.placeholders.get(&name.to_ascii_lowercase()).map(|p| p.reset.clone()).unwrap_or_default();
            // The default pgcrypto gives its setting.
            let value = match value.is_empty() && name.eq_ignore_ascii_case("pgcrypto.builtin_crypto_enabled") {
                true => "on".to_string(),
                false => value,
            };
            assign_placeholder(inner, name, value.clone(), scope);
            return Ok(value);
        }
        let idx = lookup(inner, name)?;
        let def = inner.slots[idx].def;
        check_settable(inner, def, false)?;
        let value = inner.slots[idx].reset_val.clone();
        let source = inner.slots[idx].reset_source;
        check_log_stats(inner, idx, &value)?;
        assign(inner, idx, value.clone(), source, scope);
        Ok(value)
    }

    /// `RESET ALL`.
    pub fn reset_all(&self) -> Result<()> {
        let mut guard = self.inner.borrow_mut();
        let inner: &mut GucInner = &mut guard;
        // Even a local value equal to its reset value may mask a prior SET.
        let resets: Vec<_> = inner.placeholders.iter().map(|(name, p)| (name.clone(), p.reset.clone())).collect();
        for (name, value) in resets {
            assign_placeholder(inner, &name, value, GucScope::Session);
        }
        for idx in 0..inner.slots.len() {
            let def = inner.slots[idx].def;
            // PG 18.7 `src/backend/utils/misc/guc.c::ResetAllOptions`: reset session-modified
            // PGC_USERSET and PGC_SUSET parameters back to `reset_val` without checking
            // superuser rights, while skipping `GUC_NO_RESET_ALL` exclusions (e.g. `role`,
            // `session_authorization`).
            if inner.slots[idx].source != GucSource::Session {
                continue;
            }
            if !matches!(def.context, GucContext::User | GucContext::Superuser) {
                continue;
            }
            if NO_RESET_ALL.iter().any(|n| n.eq_ignore_ascii_case(def.name)) {
                continue;
            }
            let value = inner.slots[idx].reset_val.clone();
            let source = inner.slots[idx].reset_source;
            assign(inner, idx, value, source, GucScope::Session);
        }
        Ok(())
    }

    /// `SHOW ALL` rows `(name, setting, description)` sorted by name (hidden excluded).
    pub fn show_all(&self) -> Result<Vec<(String, String, String)>> {
        let inner = self.inner.borrow();
        let mut rows: Vec<(String, String, String)> = inner
            .slots
            .iter()
            .filter(|s| !is_hidden(s.def))
            .map(|s| (s.def.name.to_string(), display_value(&inner.slots, s), s.def.short_desc.to_string()))
            .collect();
        if inner.auto_explain_loaded {
            for def in AUTO_EXPLAIN_DEFS {
                let setting = inner
                    .placeholders
                    .get(def.name)
                    .map(|p| p.value.clone())
                    .unwrap_or_else(|| def.boot_val.to_string());
                rows.push((def.name.to_string(), setting, def.short_desc.to_string()));
            }
        }
        rows.sort_by(|a, b| name_cmp(&a.0, &b.0));
        Ok(rows)
    }

    /// `pg_settings` rows.
    pub fn setting_rows(&self) -> Result<Vec<SettingRow>> {
        let inner = self.inner.borrow();
        let archive_off = !archive_active(&inner.slots);
        let mut rows: Vec<SettingRow> = inner
            .slots
            .iter()
            .filter(|s| !is_hidden(s.def))
            .map(|s| setting_row(s, archive_off))
            .collect();
        if inner.auto_explain_loaded {
            for def in AUTO_EXPLAIN_DEFS {
                let (val, reset_val) = inner
                    .placeholders
                    .get(def.name)
                    .map(|p| (p.value.clone(), p.reset.clone()))
                    .unwrap_or_else(|| (def.boot_val.to_string(), def.boot_val.to_string()));
                let source = if val == reset_val { GucSource::Default } else { GucSource::Session };
                let slot = GucSlot { def, value: val, source, reset_val, reset_source: GucSource::Default };
                rows.push(setting_row(&slot, archive_off));
            }
        }
        Ok(rows)
    }

    /// Read and validate the engine's compiled-in PG 18.7 preset options
    /// (`block_size`, `max_function_args`, `debug_assertions`).
    pub fn engine_presets(&self) -> Result<EnginePresetGucs> {
        let block_size = self.show("block_size")?.parse::<usize>().map_err(|_| {
            PgError::new(SqlState::INTERNAL_ERROR, "invalid preset value for \"block_size\"")
        })?;
        let expected_block_size = pgarbor_storage::format::consts::DEFAULT_PAGE_SIZE as usize;
        if block_size != expected_block_size {
            return Err(PgError::new(
                SqlState::INTERNAL_ERROR,
                format!("preset \"block_size\" ({block_size}) does not match engine page size ({expected_block_size})"),
            ));
        }
        let max_function_args = self.show("max_function_args")?.parse::<usize>().map_err(|_| {
            PgError::new(SqlState::INTERNAL_ERROR, "invalid preset value for \"max_function_args\"")
        })?;
        if max_function_args != 100 {
            return Err(PgError::new(
                SqlState::INTERNAL_ERROR,
                format!("preset \"max_function_args\" ({max_function_args}) does not match expected value (100)"),
            ));
        }
        let debug_raw = self.show("debug_assertions")?;
        let debug_assertions = guc_value::parse_bool(&debug_raw)?.ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, "invalid preset value for \"debug_assertions\"")
        })?;
        Ok(EnginePresetGucs { block_size, max_function_args, debug_assertions })
    }

    /// Return the active `auto_explain` configuration when loaded and enabled (`log_min_duration >= 0`
    /// and `sample_rate > 0`). Returns `None` immediately when not loaded or disabled.
    pub(crate) fn auto_explain_config(&self) -> Option<AutoExplainConfig> {
        let inner = self.inner.borrow();
        if !inner.auto_explain_loaded {
            return None;
        }
        let get = |name: &str, default: &'static str| {
            inner.placeholders.get(name).map(|p| p.value.as_str()).unwrap_or(default)
        };
        let min_dur_def = find_auto_explain_def("auto_explain.log_min_duration")?;
        let log_min_duration_ms = guc_value::parse_int(min_dur_def, get(min_dur_def.name, min_dur_def.boot_val)).ok()?;
        if log_min_duration_ms < 0 {
            return None;
        }
        let sample_def = find_auto_explain_def("auto_explain.sample_rate")?;
        let sample_rate = guc_value::parse_real(sample_def, get(sample_def.name, sample_def.boot_val)).ok()?;
        if sample_rate <= 0.0 {
            return None;
        }
        let log_analyze = get("auto_explain.log_analyze", "off") == "on";
        let log_verbose = get("auto_explain.log_verbose", "off") == "on";
        let log_buffers = get("auto_explain.log_buffers", "off") == "on";
        let log_format = match get("auto_explain.log_format", "text") {
            "xml" => "xml",
            "json" => "json",
            "yaml" => "yaml",
            _ => "text",
        };
        let log_level = match get("auto_explain.log_level", "log") {
            "notice" => Severity::Notice,
            "warning" => Severity::Warning,
            "info" => Severity::Info,
            "debug1" | "debug2" | "debug3" | "debug4" | "debug5" => Severity::Debug,
            _ => Severity::Log,
        };
        Some(AutoExplainConfig {
            log_min_duration_ms,
            log_analyze,
            log_verbose,
            log_buffers,
            log_format,
            sample_rate,
            log_level,
        })
    }
}
