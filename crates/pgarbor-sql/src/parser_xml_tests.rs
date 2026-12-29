/// Each level is the operand of two `XMLEXISTS`, so expanding an operand again after finding
/// `PASSING` would double the work per level and never finish here.
#[test]
fn nested_xmlexists_paths_expand_each_operand_once() {
    let mut path = "'/r'".to_string();
    for _ in 0..24 {
        path = format!("(CASE WHEN XMLEXISTS({path} PASSING ('<r/>'::xml)) THEN '/r' ELSE '/x' END)");
    }
    let sql = format!("SELECT XMLEXISTS({path} PASSING BY REF ('<r/>'::xml) BY VALUE)");
    // Parsing expressions this deep needs more than a test thread's stack in a debug build.
    let parse = move || crate::parser::parse(&sql).map(|statements| statements.len());
    let parsed = std::thread::Builder::new().stack_size(64 << 20).spawn(parse).expect("thread").join();
    assert_eq!(parsed.expect("no panic").expect("valid SQL"), 1);
}
