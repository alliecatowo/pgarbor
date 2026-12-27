use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// `word, ts_lexize, to_tsvector` as PostgreSQL 18.6 returned them with `en_US.dic` and
/// `en_US.aff` mounted as `english.dict` and `english.affix`.
const ORACLE: &str = include_str!("../fixtures/ispell_english.tsv");

#[test]
fn english_ispell_files_read_as_postgresql_reads_them() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TEXT SEARCH CONFIGURATION public.english ( COPY = pg_catalog.english )",
        "CREATE TEXT SEARCH DICTIONARY english_ispell ( TEMPLATE = ispell, DictFile = english, AffFile = english, StopWords = english )",
        "ALTER TEXT SEARCH CONFIGURATION public.english ALTER MAPPING FOR asciiword WITH english_ispell, english_stem",
    ] {
        execute(&mut s, sql);
    }
    let debug = rows(
        &mut s,
        "SELECT concat_ws('|', alias, token, dictionaries::text, dictionary::text, lexemes::text) \
         FROM ts_debug('public.english', 'The Brightest supernovaes') WITH ORDINALITY \
         AS t(alias, description, token, dictionaries, dictionary, lexemes, n) ORDER BY n",
    );
    let want = [
        "asciiword|The|{english_ispell,english_stem}|english_ispell|{}",
        "blank| |{}",
        "asciiword|Brightest|{english_ispell,english_stem}|english_ispell|{bright}",
        "blank| |{}",
        "asciiword|supernovaes|{english_ispell,english_stem}|english_stem|{supernova}",
    ];
    assert_eq!(debug, want.map(|row| vec![Datum::text(row)]).to_vec());
    let mut differ = Vec::new();
    for line in ORACLE.lines() {
        let mut fields = line.split('\t');
        let (word, lexized, vector) = (fields.next().unwrap(), fields.next().unwrap(), fields.next().unwrap_or(""));
        let literal = word.replace('\'', "''");
        let sql = format!(
            "SELECT coalesce(ts_lexize('english_ispell', '{literal}')::text, 'NULL'), to_tsvector('public.english', '{literal}'::text)::text"
        );
        let got = rows(&mut s, &sql);
        if got != vec![vec![Datum::text(lexized), Datum::text(vector)]] {
            differ.push(format!("{word}: PostgreSQL {lexized} {vector}, got {got:?}"));
        }
    }
    assert!(differ.is_empty(), "{} differ, first:\n{}", differ.len(), differ.iter().take(15).cloned().collect::<Vec<_>>().join("\n"));
}
