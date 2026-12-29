use super::*;

/// On a system that names no file identity a hard link of the database cannot be told from another file.
#[test]
fn without_a_file_identity_an_existing_file_is_not_written_over() {
    let dir = std::env::temp_dir().join(format!("pgarbor-create-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("directory");
    let (database, link, new) = (dir.join("db"), dir.join("link"), dir.join("new"));
    std::fs::write(&database, b"data").expect("database");
    std::fs::hard_link(&database, &link).expect("link");
    for path in [&database, &link] {
        let made = create_identified(path, Some(&database), None).expect("open");
        assert!(matches!(made, Created::Unidentified));
        assert_eq!(std::fs::read(&database).expect("read"), b"data");
    }
    assert!(matches!(create_identified(&new, Some(&database), None), Ok(Created::File(_))));
    // Without a database file there is nothing to protect.
    assert!(matches!(create_identified(&new, None, None), Ok(Created::File(_))));
    std::fs::remove_dir_all(&dir).expect("remove");
}
