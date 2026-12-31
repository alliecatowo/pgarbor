use super::perm::{disallowed_action, serial_kind};
use super::*;
use pgarbor_catalog::ddl::spec::SerialKind;
use pgarbor_catalog::model::RelKind;
use sqlparser::ast::{AlterTableOperation, DataType, Ident, ObjectName};

    #[test]
    fn quote_ident_keeps_simple_names_and_quotes_the_rest() {
        assert_eq!(quote_ident("a"), "a");
        assert_eq!(quote_ident("col_2"), "col_2");
        assert_eq!(quote_ident("Mixed"), "\"Mixed\"");
        assert_eq!(quote_ident("a b"), "\"a b\"");
        assert_eq!(quote_ident("q\"x"), "\"q\"\"x\"");
        assert_eq!(quote_ident(""), "\"\"");
    }

    #[test]
    fn serial_pseudo_names_map_to_kinds() {
        let big = DataType::Custom(ObjectName::from(vec![Ident::new("bigserial")]), vec![]);
        assert_eq!(serial_kind(&big), Some(SerialKind::Big));
        let small = DataType::Custom(ObjectName::from(vec![Ident::new("SERIAL2")]), vec![]);
        assert_eq!(serial_kind(&small), Some(SerialKind::Small));
        let other = DataType::Custom(ObjectName::from(vec![Ident::new("mood")]), vec![]);
        assert_eq!(serial_kind(&other), None);
    }

    #[test]
    fn relkind_permissions_follow_atsimplepermissions() {
        let logged = AlterTableOperation::SetLogged;
        assert_eq!(disallowed_action(None, RelKind::Table, &logged), None);
        assert_eq!(
            disallowed_action(None, RelKind::Sequence, &logged),
            Some("SET LOGGED")
        );
        assert_eq!(
            disallowed_action(None, RelKind::View, &logged),
            Some("SET LOGGED")
        );
        let rename_col = AlterTableOperation::RenameColumn {
            old_column_name: Ident::new("a"),
            new_column_name: Ident::new("b"),
        };
        assert_eq!(disallowed_action(None, RelKind::View, &rename_col), None);
        assert_eq!(
            disallowed_action(None, RelKind::Index, &rename_col),
            Some("RENAME COLUMN")
        );
    }

    #[test]
    fn dropped_placeholders_are_not_identifiers() {
        let p = dropped_placeholder(3);
        assert!(p.starts_with('.'));
        assert!(!is_system_column(&p));
        assert!(is_system_column("ctid"));
        assert!(!is_system_column("ctid2"));
    }
