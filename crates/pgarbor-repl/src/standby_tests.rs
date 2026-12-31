use super::*;

fn sample_entry(commit_seq: u64) -> HistoryEntry {
    HistoryEntry {
        branch_id: [1u8; 16],
        commit_seq,
        unix_us: 1000,
        data_root: 10,
        directory_root: 20,
        extra_databases: Vec::new(),
    }
}

#[test]
fn append_history_file_is_atomic_when_later_entry_fails_encoding() {
    let dir = tempfile::tempdir().unwrap();
    let data_path = dir.path().join("standby.pga");
    let hist_path = sibling_path(&data_path, STANDBY_HISTORY_SUFFIX);

    let entries = vec![sample_entry(1), sample_entry(2)];
    let fail_second = |e: &HistoryEntry| {
        if e.commit_seq == 2 {
            Err(PgError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "encoded standby history entry exceeds u32::MAX",
            ))
        } else {
            encode_history_entry(e)
        }
    };

    let err = append_history_file_with(&data_path, &entries, fail_second).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    assert!(!hist_path.exists());

    append_history_file(&data_path, &[sample_entry(10)]).unwrap();
    let before = std::fs::read(&hist_path).unwrap();

    let err = append_history_file_with(&data_path, &entries, fail_second).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    let after = std::fs::read(&hist_path).unwrap();
    assert_eq!(after, before);
    assert_eq!(read_history_file(&data_path).unwrap().len(), 1);
}
