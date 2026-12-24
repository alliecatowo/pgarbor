//! Publications: PG `commands/publicationcmds.c` CREATE, ALTER and DROP PUBLICATION, with the option
//! parsing of `parse_publication_options`. Only `FOR ALL TABLES` membership is modelled; table and
//! schema lists are refused by the binder before they reach this module.

use super::ext_spec::{AlterExt, DefItem, DefVal};
use super::range_type::conflicting_options;
use super::schema::{check_can_set_role, check_database_create};
use crate::acl::RoleGraph;
use crate::errors;
use crate::model::ext::{ExtObject, Publication};
use crate::model::{ObjClass, ObjectAddress};
use crate::txn::CatalogTxn;
use crate::DropBehavior;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// The options a WITH list names. `None` means the option was not written, so ALTER keeps the
/// stored value and CREATE uses the default. `actions` is in the order insert, update, delete,
/// truncate.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct GivenOptions {
    pub actions: Option<[bool; 4]>,
    pub via_partition_root: Option<bool>,
    pub generated_stored: Option<bool>,
}

/// `defGetString`: the value of an option that must carry one.
fn def_string(d: &DefItem) -> Result<String> {
    match &d.value {
        Some(DefVal::Str(s)) | Some(DefVal::Number(s)) => Ok(s.clone()),
        _ => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires a parameter", d.name))),
    }
}

/// `defGetBoolean`: a missing value means true; otherwise the usual boolean spellings.
fn def_bool(d: &DefItem) -> Result<bool> {
    let text = match &d.value {
        None => return Ok(true),
        Some(DefVal::Str(s)) | Some(DefVal::Number(s)) => s.to_ascii_lowercase(),
        Some(_) => String::new(),
    };
    match text.as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires a Boolean value", d.name))),
    }
}

/// `SplitIdentifierString` over a `publish` list: comma-separated plain identifiers, folded to
/// lower case. Quoted identifiers are not accepted here yet.
fn split_identifiers(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for raw in text.split(',') {
        let item = raw.trim_matches(|c: char| c.is_ascii_whitespace());
        let mut chars = item.chars();
        let first = chars.next()?;
        if !(first.is_ascii_alphabetic() || first == '_') {
            return None;
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') {
            return None;
        }
        out.push(item.to_ascii_lowercase());
    }
    Some(out)
}

/// `parse_publication_options`: the WITH list of CREATE and ALTER PUBLICATION.
pub(crate) fn parse_publication_options(defs: &[DefItem]) -> Result<GivenOptions> {
    let mut opts = GivenOptions::default();
    for d in defs {
        match d.name.as_str() {
            "publish" => {
                if opts.actions.is_some() {
                    return Err(conflicting_options(d));
                }
                // Only the listed actions are published.
                let mut actions = [false; 4];
                let text = def_string(d)?;
                let Some(names) = split_identifiers(&text) else {
                    return Err(PgError::new(SqlState::SYNTAX_ERROR, "invalid list syntax in parameter \"publish\""));
                };
                for name in names {
                    let slot = match name.as_str() {
                        "insert" => 0,
                        "update" => 1,
                        "delete" => 2,
                        "truncate" => 3,
                        _ => {
                            return Err(PgError::new(
                                SqlState::SYNTAX_ERROR,
                                format!("unrecognized value for publication option \"publish\": \"{name}\""),
                            ))
                        }
                    };
                    actions[slot] = true;
                }
                opts.actions = Some(actions);
            }
            "publish_via_partition_root" => {
                if opts.via_partition_root.is_some() {
                    return Err(conflicting_options(d));
                }
                opts.via_partition_root = Some(def_bool(d)?);
            }
            "publish_generated_columns" => {
                if opts.generated_stored.is_some() {
                    return Err(conflicting_options(d));
                }
                let value = match &d.value {
                    Some(DefVal::Str(s)) | Some(DefVal::Number(s)) => s.clone(),
                    _ => String::new(),
                };
                opts.generated_stored = Some(match value.to_ascii_lowercase().as_str() {
                    "none" => false,
                    "stored" => true,
                    _ => {
                        return Err(PgError::new(
                            SqlState::SYNTAX_ERROR,
                            format!("invalid value for publication parameter \"publish_generated_columns\": \"{value}\""),
                        )
                        .with_detail("Valid values are \"none\" and \"stored\"."))
                    }
                });
            }
            other => {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("unrecognized publication parameter: \"{other}\""),
                ))
            }
        }
    }
    Ok(opts)
}

fn does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("publication \"{name}\" does not exist"))
}

fn not_superuser_owner(publication: &Publication) -> PgError {
    let message = format!("permission denied to change owner of publication \"{}\"", publication.name);
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, message)
        .with_hint("The owner of a FOR ALL TABLES publication must be a superuser.")
}

impl CatalogTxn<'_> {
    fn publication_by_name(&mut self, name: &str) -> Result<Option<Publication>> {
        Ok(self.snapshot()?.publications().into_iter().find(|p| p.name == name).cloned())
    }

    /// The stored publication `name`: 42704 when missing, 42501 unless the current user owns it.
    fn owned_publication(&mut self, name: &str) -> Result<Publication> {
        let publication = self.publication_by_name(name)?.ok_or_else(|| does_not_exist(name))?;
        if !self.current_is_superuser_ext()? && publication.owner != self.current_user() {
            return Err(errors::must_be_owner("publication", name));
        }
        Ok(publication)
    }

    /// CREATE PUBLICATION name [FOR ALL TABLES] [WITH (options)] (`CreatePublication`).
    pub fn create_publication(&mut self, name: &str, all_tables: bool, defs: &[DefItem]) -> Result<ObjectAddress> {
        let snap = self.snapshot()?;
        let database = self.session_database()?;
        let graph = RoleGraph::build(&snap, database)?;
        check_database_create(&snap, &graph, database, self.current_user())?;
        if all_tables && !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "must be superuser to create FOR ALL TABLES publication",
            ));
        }
        if self.publication_by_name(name)?.is_some() {
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("publication \"{name}\" already exists")));
        }
        let given = parse_publication_options(defs)?;
        let [insert, update, delete, truncate] = given.actions.unwrap_or([true; 4]);
        let oid = self.new_oid()?;
        let owner = self.current_user();
        let publication = Publication {
            oid,
            name: name.into(),
            owner,
            all_tables,
            insert,
            update,
            delete,
            truncate,
            via_partition_root: given.via_partition_root.unwrap_or(false),
            generated_stored: given.generated_stored.unwrap_or(false),
        };
        self.put_ext(ExtObject::Publication(publication))?;
        Ok(ObjectAddress::new(ObjClass::Publication, oid))
    }

    /// ALTER PUBLICATION name SET (options) (`AlterPublicationOptions`): only the written options change.
    pub fn alter_publication_options(&mut self, name: &str, defs: &[DefItem]) -> Result<()> {
        let mut publication = self.owned_publication(name)?;
        let given = parse_publication_options(defs)?;
        if let Some([insert, update, delete, truncate]) = given.actions {
            publication.insert = insert;
            publication.update = update;
            publication.delete = delete;
            publication.truncate = truncate;
        }
        if let Some(via) = given.via_partition_root {
            publication.via_partition_root = via;
        }
        if let Some(stored) = given.generated_stored {
            publication.generated_stored = stored;
        }
        self.put_ext(ExtObject::Publication(publication))
    }

    /// ALTER PUBLICATION name RENAME TO / OWNER TO (`RenamePublication`, `AlterPublicationOwner`).
    pub fn alter_publication(&mut self, name: &str, action: &AlterExt) -> Result<()> {
        let mut publication = self.owned_publication(name)?;
        match action {
            AlterExt::Rename(new_name) => {
                if self.publication_by_name(new_name)?.is_some() {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("publication \"{new_name}\" already exists"),
                    ));
                }
                publication.name = new_name.clone();
            }
            AlterExt::Owner(owner) => self.set_publication_owner(&mut publication, *owner)?,
            AlterExt::SetSchema(_) => return Err(PgError::internal("publications have no schema")),
        }
        self.put_ext(ExtObject::Publication(publication))
    }

    /// `AlterPublicationOwner_internal`: a FOR ALL TABLES publication needs a superuser owner.
    pub(super) fn set_publication_owner(&mut self, publication: &mut Publication, owner: Oid) -> Result<()> {
        if publication.owner == owner {
            return Ok(());
        }
        // PG `AlterPublicationOwner_internal` checks nothing when a superuser makes the change.
        if self.current_is_superuser_ext()? {
            if publication.all_tables && !self.is_superuser(owner)? {
                return Err(not_superuser_owner(publication));
            }
            publication.owner = owner;
            return Ok(());
        }
        let snap = self.snapshot()?;
        let database = self.session_database()?;
        let graph = RoleGraph::build(&snap, database)?;
        check_can_set_role(&snap, &graph, self.current_user(), owner)?;
        check_database_create(&snap, &graph, database, owner)?;
        if publication.all_tables && !self.is_superuser(owner)? {
            return Err(not_superuser_owner(publication));
        }
        publication.owner = owner;
        Ok(())
    }

    /// DROP PUBLICATION [IF EXISTS] names [CASCADE | RESTRICT] (`DropPublication`).
    pub fn drop_publications(&mut self, if_exists: bool, names: &[String], cascade: bool) -> Result<()> {
        let mut targets = Vec::new();
        for name in names {
            match self.publication_by_name(name)? {
                Some(publication) => {
                    if !self.current_is_superuser_ext()? && publication.owner != self.current_user() {
                        return Err(errors::must_be_owner("publication", name));
                    }
                    targets.push(ObjectAddress::new(ObjClass::Publication, publication.oid));
                }
                None if if_exists => {
                    self.notice(PgError::notice(format!("publication \"{name}\" does not exist, skipping")));
                }
                None => return Err(does_not_exist(name)),
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(name: &str, value: Option<&str>) -> DefItem {
        DefItem { name: name.into(), value: value.map(|v| DefVal::Str(v.into())), pos: None, arg_pos: None }
    }

    #[test]
    fn no_options_means_nothing_given() {
        assert_eq!(parse_publication_options(&[]).unwrap(), GivenOptions::default());
    }

    #[test]
    fn publish_list_records_only_listed_actions() {
        let given = parse_publication_options(&[opt("publish", Some("Insert, UPDATE"))]).unwrap();
        assert_eq!(given.actions, Some([true, true, false, false]));
    }

    #[test]
    fn unknown_publish_action_is_a_syntax_error() {
        let e = parse_publication_options(&[opt("publish", Some("cluster, vacuum"))]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "unrecognized value for publication option \"publish\": \"cluster\"");
    }

    #[test]
    fn unknown_parameter_is_named() {
        let e = parse_publication_options(&[opt("foo", None)]).unwrap_err();
        assert_eq!(e.message, "unrecognized publication parameter: \"foo\"");
    }

    #[test]
    fn generated_columns_accept_none_and_stored_only() {
        let stored = parse_publication_options(&[opt("publish_generated_columns", Some("stored"))]).unwrap();
        assert_eq!(stored.generated_stored, Some(true));
        let e = parse_publication_options(&[opt("publish_generated_columns", None)]).unwrap_err();
        assert_eq!(e.message, "invalid value for publication parameter \"publish_generated_columns\": \"\"");
        assert_eq!(e.detail.as_deref(), Some("Valid values are \"none\" and \"stored\"."));
    }
}
