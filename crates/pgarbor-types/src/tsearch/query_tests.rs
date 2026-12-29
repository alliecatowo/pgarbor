use super::*;

#[cfg(test)]
mod recv_tests {
    use super::TsQuery;
    use pgarbor_common::SqlState;

    /// One operand item of the binary form: type 1, weight, prefix flag, NUL-terminated word.
    fn val(word: &[u8]) -> Vec<u8> {
        let mut out = vec![1, 0, 0];
        out.extend_from_slice(word);
        out.push(0);
        out
    }

    /// Item count followed by the items.
    fn query(count: i32, items: &[u8]) -> Vec<u8> {
        let mut out = count.to_be_bytes().to_vec();
        out.extend_from_slice(items);
        out
    }

    #[test]
    fn zero_items_is_the_empty_value() {
        // Value from PostgreSQL 18.7: an item count of zero is accepted, not "operand not found".
        let q = TsQuery::recv(&query(0, &[])).unwrap();
        assert!(q.is_empty());
    }

    #[test]
    fn empty_lexeme_is_refused_with_the_18_7_message() {
        let err = TsQuery::recv(&query(1, &val(b""))).unwrap_err();
        assert_eq!(err.message, "invalid tsquery: empty operand");
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    }

    #[test]
    fn phrase_distance_limit_follows_18_7() {
        // 'b' <distance> 'a': the right operand is written first, as in the binary form.
        let phrase = |distance: u16| {
            let mut items = vec![2, 4];
            items.extend_from_slice(&distance.to_be_bytes());
            items.extend(val(b"b"));
            items.extend(val(b"a"));
            query(3, &items)
        };
        assert!(TsQuery::recv(&phrase(16384)).is_ok());
        let err = TsQuery::recv(&phrase(16385)).unwrap_err();
        assert_eq!(err.message, "invalid tsquery: invalid phrase distance 16385");
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    }

    #[test]
    fn a_broken_tree_raises_the_errors_of_tsqueryrecv() {
        // PostgreSQL 18.7: binary COPY of these bytes into a tsquery column.
        let (and, or): ([u8; 2], [u8; 2]) = ([2, 2], [2, 3]);
        let [a, b, c] = [val(b"a"), val(b"b"), val(b"c")];
        for (size, items, message) in [
            (1, and.to_vec(), "invalid pointer to right operand"),
            (4, [&and[..], &a, &b, &c].concat(), "malformed tsquery: extra nodes"),
            (2, [&a[..], &b].concat(), "malformed tsquery: extra nodes"),
            (3, [&or[..], &and, &a].concat(), "malformed tsquery: operand not found"),
        ] {
            let err = TsQuery::recv(&query(size, &items)).unwrap_err();
            assert_eq!((err.sqlstate, err.message.as_str()), (SqlState::INTERNAL_ERROR, message));
        }
        let err = TsQuery::recv(&query(2, &a)).unwrap_err();
        assert_eq!((err.sqlstate, err.message.as_str()), (SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
    }
}

#[cfg(test)]
mod parse_limit_tests {
    use super::TsQuery;
    use pgarbor_common::SqlState;

    #[test]
    fn pending_negations_stop_at_the_operator_stack_limit() {
        // Values from PostgreSQL 18.7: the 33rd pending `!` is "tsquery is too complex" (54000).
        let nots = |n: usize| format!("{}a", "!".repeat(n));
        assert!(TsQuery::parse(&nots(32)).is_ok());
        let err = TsQuery::parse(&nots(33)).unwrap_err();
        assert_eq!(err.message, "tsquery is too complex");
        assert_eq!(err.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    }

    #[test]
    fn nested_groups_report_the_stack_depth_limit() {
        // Each group starts a fresh operator stack, so only the depth of nesting is refused.
        // PostgreSQL 18.7 reads 8000 groups and refuses 9000; negations of groups cost it no stack.
        let groups = |open: &str, n: usize| TsQuery::parse(&format!("{}a{}", open.repeat(n), ")".repeat(n)));
        assert!(groups("(", 8000).is_ok());
        assert!(groups("!(", 1023).is_ok());
        let err = groups("(", 9000).unwrap_err();
        assert_eq!(err.message, "stack depth limit exceeded");
        assert_eq!(err.sqlstate, SqlState::STATEMENT_TOO_COMPLEX);
    }
}
