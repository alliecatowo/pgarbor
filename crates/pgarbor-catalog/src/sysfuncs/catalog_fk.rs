//! Catalog foreign-key relationships of PostgreSQL 18.6 (`sys_fk_relationships` in the generated
//! `system_fk_info.h`, which `genbki.pl` builds from the `FOREIGN_KEY` declarations of the catalog
//! headers). `pg_get_catalog_foreign_keys()` returns them in this order. Each entry: the referencing
//! catalog and its OID, the referenced catalog and its OID, the referencing and referenced columns,
//! whether the last referencing column is an array, and whether a zero value is allowed (`is_opt`).
//! The table is data taken from the PostgreSQL headers; regenerate it with `genbki.pl` when they change.

/// One catalog foreign key (PG `SysFKRelationship`).
pub struct CatalogFk {
    pub fk_table: u32,
    pub pk_table: u32,
    pub fk_cols: &'static [&'static str],
    pub pk_cols: &'static [&'static str],
    pub is_array: bool,
    pub is_opt: bool,
}

pub const CATALOG_FKS: &[CatalogFk] = &[
    // pg_proc => pg_namespace
    CatalogFk { fk_table: 1255, pk_table: 2615, fk_cols: &["pronamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_proc => pg_authid
    CatalogFk { fk_table: 1255, pk_table: 1260, fk_cols: &["proowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_proc => pg_language
    CatalogFk { fk_table: 1255, pk_table: 2612, fk_cols: &["prolang"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_proc => pg_type
    CatalogFk { fk_table: 1255, pk_table: 1247, fk_cols: &["provariadic"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_proc => pg_proc
    CatalogFk { fk_table: 1255, pk_table: 1255, fk_cols: &["prosupport"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_proc => pg_type
    CatalogFk { fk_table: 1255, pk_table: 1247, fk_cols: &["prorettype"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_proc => pg_type
    CatalogFk { fk_table: 1255, pk_table: 1247, fk_cols: &["proargtypes"], pk_cols: &["oid"], is_array: true, is_opt: false },
    // pg_proc => pg_type
    CatalogFk { fk_table: 1255, pk_table: 1247, fk_cols: &["proallargtypes"], pk_cols: &["oid"], is_array: true, is_opt: false },
    // pg_proc => pg_type
    CatalogFk { fk_table: 1255, pk_table: 1247, fk_cols: &["protrftypes"], pk_cols: &["oid"], is_array: true, is_opt: false },
    // pg_type => pg_namespace
    CatalogFk { fk_table: 1247, pk_table: 2615, fk_cols: &["typnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_type => pg_authid
    CatalogFk { fk_table: 1247, pk_table: 1260, fk_cols: &["typowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_type => pg_class
    CatalogFk { fk_table: 1247, pk_table: 1259, fk_cols: &["typrelid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_type => pg_proc
    CatalogFk { fk_table: 1247, pk_table: 1255, fk_cols: &["typsubscript"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_type => pg_type
    CatalogFk { fk_table: 1247, pk_table: 1247, fk_cols: &["typelem"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_type => pg_type
    CatalogFk { fk_table: 1247, pk_table: 1247, fk_cols: &["typarray"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_type => pg_proc
    CatalogFk { fk_table: 1247, pk_table: 1255, fk_cols: &["typinput"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_type => pg_proc
    CatalogFk { fk_table: 1247, pk_table: 1255, fk_cols: &["typoutput"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_type => pg_proc
    CatalogFk { fk_table: 1247, pk_table: 1255, fk_cols: &["typreceive"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_type => pg_proc
    CatalogFk { fk_table: 1247, pk_table: 1255, fk_cols: &["typsend"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_type => pg_proc
    CatalogFk { fk_table: 1247, pk_table: 1255, fk_cols: &["typmodin"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_type => pg_proc
    CatalogFk { fk_table: 1247, pk_table: 1255, fk_cols: &["typmodout"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_type => pg_proc
    CatalogFk { fk_table: 1247, pk_table: 1255, fk_cols: &["typanalyze"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_type => pg_type
    CatalogFk { fk_table: 1247, pk_table: 1247, fk_cols: &["typbasetype"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_type => pg_collation
    CatalogFk { fk_table: 1247, pk_table: 3456, fk_cols: &["typcollation"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_attribute => pg_class
    CatalogFk { fk_table: 1249, pk_table: 1259, fk_cols: &["attrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_attribute => pg_type
    CatalogFk { fk_table: 1249, pk_table: 1247, fk_cols: &["atttypid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_attribute => pg_collation
    CatalogFk { fk_table: 1249, pk_table: 3456, fk_cols: &["attcollation"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_class => pg_namespace
    CatalogFk { fk_table: 1259, pk_table: 2615, fk_cols: &["relnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_class => pg_type
    CatalogFk { fk_table: 1259, pk_table: 1247, fk_cols: &["reltype"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_class => pg_type
    CatalogFk { fk_table: 1259, pk_table: 1247, fk_cols: &["reloftype"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_class => pg_authid
    CatalogFk { fk_table: 1259, pk_table: 1260, fk_cols: &["relowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_class => pg_am
    CatalogFk { fk_table: 1259, pk_table: 2601, fk_cols: &["relam"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_class => pg_tablespace
    CatalogFk { fk_table: 1259, pk_table: 1213, fk_cols: &["reltablespace"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_class => pg_class
    CatalogFk { fk_table: 1259, pk_table: 1259, fk_cols: &["reltoastrelid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_class => pg_class
    CatalogFk { fk_table: 1259, pk_table: 1259, fk_cols: &["relrewrite"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_attrdef => pg_class
    CatalogFk { fk_table: 2604, pk_table: 1259, fk_cols: &["adrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_attrdef => pg_attribute
    CatalogFk { fk_table: 2604, pk_table: 1249, fk_cols: &["adrelid", "adnum"], pk_cols: &["attrelid", "attnum"], is_array: false, is_opt: false },
    // pg_constraint => pg_namespace
    CatalogFk { fk_table: 2606, pk_table: 2615, fk_cols: &["connamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_constraint => pg_class
    CatalogFk { fk_table: 2606, pk_table: 1259, fk_cols: &["conrelid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_constraint => pg_type
    CatalogFk { fk_table: 2606, pk_table: 1247, fk_cols: &["contypid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_constraint => pg_class
    CatalogFk { fk_table: 2606, pk_table: 1259, fk_cols: &["conindid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_constraint => pg_constraint
    CatalogFk { fk_table: 2606, pk_table: 2606, fk_cols: &["conparentid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_constraint => pg_class
    CatalogFk { fk_table: 2606, pk_table: 1259, fk_cols: &["confrelid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_constraint => pg_operator
    CatalogFk { fk_table: 2606, pk_table: 2617, fk_cols: &["conpfeqop"], pk_cols: &["oid"], is_array: true, is_opt: false },
    // pg_constraint => pg_operator
    CatalogFk { fk_table: 2606, pk_table: 2617, fk_cols: &["conppeqop"], pk_cols: &["oid"], is_array: true, is_opt: false },
    // pg_constraint => pg_operator
    CatalogFk { fk_table: 2606, pk_table: 2617, fk_cols: &["conffeqop"], pk_cols: &["oid"], is_array: true, is_opt: false },
    // pg_constraint => pg_operator
    CatalogFk { fk_table: 2606, pk_table: 2617, fk_cols: &["conexclop"], pk_cols: &["oid"], is_array: true, is_opt: false },
    // pg_constraint => pg_attribute
    CatalogFk { fk_table: 2606, pk_table: 1249, fk_cols: &["conrelid", "conkey"], pk_cols: &["attrelid", "attnum"], is_array: true, is_opt: true },
    // pg_constraint => pg_attribute
    CatalogFk { fk_table: 2606, pk_table: 1249, fk_cols: &["confrelid", "confkey"], pk_cols: &["attrelid", "attnum"], is_array: true, is_opt: false },
    // pg_inherits => pg_class
    CatalogFk { fk_table: 2611, pk_table: 1259, fk_cols: &["inhrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_inherits => pg_class
    CatalogFk { fk_table: 2611, pk_table: 1259, fk_cols: &["inhparent"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_index => pg_class
    CatalogFk { fk_table: 2610, pk_table: 1259, fk_cols: &["indexrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_index => pg_class
    CatalogFk { fk_table: 2610, pk_table: 1259, fk_cols: &["indrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_index => pg_collation
    CatalogFk { fk_table: 2610, pk_table: 3456, fk_cols: &["indcollation"], pk_cols: &["oid"], is_array: true, is_opt: true },
    // pg_index => pg_opclass
    CatalogFk { fk_table: 2610, pk_table: 2616, fk_cols: &["indclass"], pk_cols: &["oid"], is_array: true, is_opt: false },
    // pg_index => pg_attribute
    CatalogFk { fk_table: 2610, pk_table: 1249, fk_cols: &["indrelid", "indkey"], pk_cols: &["attrelid", "attnum"], is_array: true, is_opt: true },
    // pg_operator => pg_namespace
    CatalogFk { fk_table: 2617, pk_table: 2615, fk_cols: &["oprnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_operator => pg_authid
    CatalogFk { fk_table: 2617, pk_table: 1260, fk_cols: &["oprowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_operator => pg_type
    CatalogFk { fk_table: 2617, pk_table: 1247, fk_cols: &["oprleft"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_operator => pg_type
    CatalogFk { fk_table: 2617, pk_table: 1247, fk_cols: &["oprright"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_operator => pg_type
    CatalogFk { fk_table: 2617, pk_table: 1247, fk_cols: &["oprresult"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_operator => pg_operator
    CatalogFk { fk_table: 2617, pk_table: 2617, fk_cols: &["oprcom"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_operator => pg_operator
    CatalogFk { fk_table: 2617, pk_table: 2617, fk_cols: &["oprnegate"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_operator => pg_proc
    CatalogFk { fk_table: 2617, pk_table: 1255, fk_cols: &["oprcode"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_operator => pg_proc
    CatalogFk { fk_table: 2617, pk_table: 1255, fk_cols: &["oprrest"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_operator => pg_proc
    CatalogFk { fk_table: 2617, pk_table: 1255, fk_cols: &["oprjoin"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_opfamily => pg_am
    CatalogFk { fk_table: 2753, pk_table: 2601, fk_cols: &["opfmethod"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_opfamily => pg_namespace
    CatalogFk { fk_table: 2753, pk_table: 2615, fk_cols: &["opfnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_opfamily => pg_authid
    CatalogFk { fk_table: 2753, pk_table: 1260, fk_cols: &["opfowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_opclass => pg_am
    CatalogFk { fk_table: 2616, pk_table: 2601, fk_cols: &["opcmethod"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_opclass => pg_namespace
    CatalogFk { fk_table: 2616, pk_table: 2615, fk_cols: &["opcnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_opclass => pg_authid
    CatalogFk { fk_table: 2616, pk_table: 1260, fk_cols: &["opcowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_opclass => pg_opfamily
    CatalogFk { fk_table: 2616, pk_table: 2753, fk_cols: &["opcfamily"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_opclass => pg_type
    CatalogFk { fk_table: 2616, pk_table: 1247, fk_cols: &["opcintype"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_opclass => pg_type
    CatalogFk { fk_table: 2616, pk_table: 1247, fk_cols: &["opckeytype"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_am => pg_proc
    CatalogFk { fk_table: 2601, pk_table: 1255, fk_cols: &["amhandler"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_amop => pg_opfamily
    CatalogFk { fk_table: 2602, pk_table: 2753, fk_cols: &["amopfamily"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_amop => pg_type
    CatalogFk { fk_table: 2602, pk_table: 1247, fk_cols: &["amoplefttype"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_amop => pg_type
    CatalogFk { fk_table: 2602, pk_table: 1247, fk_cols: &["amoprighttype"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_amop => pg_operator
    CatalogFk { fk_table: 2602, pk_table: 2617, fk_cols: &["amopopr"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_amop => pg_am
    CatalogFk { fk_table: 2602, pk_table: 2601, fk_cols: &["amopmethod"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_amop => pg_opfamily
    CatalogFk { fk_table: 2602, pk_table: 2753, fk_cols: &["amopsortfamily"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_amproc => pg_opfamily
    CatalogFk { fk_table: 2603, pk_table: 2753, fk_cols: &["amprocfamily"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_amproc => pg_type
    CatalogFk { fk_table: 2603, pk_table: 1247, fk_cols: &["amproclefttype"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_amproc => pg_type
    CatalogFk { fk_table: 2603, pk_table: 1247, fk_cols: &["amprocrighttype"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_amproc => pg_proc
    CatalogFk { fk_table: 2603, pk_table: 1255, fk_cols: &["amproc"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_language => pg_authid
    CatalogFk { fk_table: 2612, pk_table: 1260, fk_cols: &["lanowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_language => pg_proc
    CatalogFk { fk_table: 2612, pk_table: 1255, fk_cols: &["lanplcallfoid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_language => pg_proc
    CatalogFk { fk_table: 2612, pk_table: 1255, fk_cols: &["laninline"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_language => pg_proc
    CatalogFk { fk_table: 2612, pk_table: 1255, fk_cols: &["lanvalidator"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_largeobject_metadata => pg_authid
    CatalogFk { fk_table: 2995, pk_table: 1260, fk_cols: &["lomowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_largeobject => pg_largeobject_metadata
    CatalogFk { fk_table: 2613, pk_table: 2995, fk_cols: &["loid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_aggregate => pg_proc
    CatalogFk { fk_table: 2600, pk_table: 1255, fk_cols: &["aggfnoid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_aggregate => pg_proc
    CatalogFk { fk_table: 2600, pk_table: 1255, fk_cols: &["aggtransfn"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_aggregate => pg_proc
    CatalogFk { fk_table: 2600, pk_table: 1255, fk_cols: &["aggfinalfn"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_aggregate => pg_proc
    CatalogFk { fk_table: 2600, pk_table: 1255, fk_cols: &["aggcombinefn"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_aggregate => pg_proc
    CatalogFk { fk_table: 2600, pk_table: 1255, fk_cols: &["aggserialfn"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_aggregate => pg_proc
    CatalogFk { fk_table: 2600, pk_table: 1255, fk_cols: &["aggdeserialfn"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_aggregate => pg_proc
    CatalogFk { fk_table: 2600, pk_table: 1255, fk_cols: &["aggmtransfn"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_aggregate => pg_proc
    CatalogFk { fk_table: 2600, pk_table: 1255, fk_cols: &["aggminvtransfn"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_aggregate => pg_proc
    CatalogFk { fk_table: 2600, pk_table: 1255, fk_cols: &["aggmfinalfn"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_aggregate => pg_operator
    CatalogFk { fk_table: 2600, pk_table: 2617, fk_cols: &["aggsortop"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_aggregate => pg_type
    CatalogFk { fk_table: 2600, pk_table: 1247, fk_cols: &["aggtranstype"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_aggregate => pg_type
    CatalogFk { fk_table: 2600, pk_table: 1247, fk_cols: &["aggmtranstype"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_class
    CatalogFk { fk_table: 2619, pk_table: 1259, fk_cols: &["starelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_statistic => pg_operator
    CatalogFk { fk_table: 2619, pk_table: 2617, fk_cols: &["staop1"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_operator
    CatalogFk { fk_table: 2619, pk_table: 2617, fk_cols: &["staop2"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_operator
    CatalogFk { fk_table: 2619, pk_table: 2617, fk_cols: &["staop3"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_operator
    CatalogFk { fk_table: 2619, pk_table: 2617, fk_cols: &["staop4"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_operator
    CatalogFk { fk_table: 2619, pk_table: 2617, fk_cols: &["staop5"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_collation
    CatalogFk { fk_table: 2619, pk_table: 3456, fk_cols: &["stacoll1"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_collation
    CatalogFk { fk_table: 2619, pk_table: 3456, fk_cols: &["stacoll2"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_collation
    CatalogFk { fk_table: 2619, pk_table: 3456, fk_cols: &["stacoll3"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_collation
    CatalogFk { fk_table: 2619, pk_table: 3456, fk_cols: &["stacoll4"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_collation
    CatalogFk { fk_table: 2619, pk_table: 3456, fk_cols: &["stacoll5"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_statistic => pg_attribute
    CatalogFk { fk_table: 2619, pk_table: 1249, fk_cols: &["starelid", "staattnum"], pk_cols: &["attrelid", "attnum"], is_array: false, is_opt: false },
    // pg_statistic_ext => pg_class
    CatalogFk { fk_table: 3381, pk_table: 1259, fk_cols: &["stxrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_statistic_ext => pg_namespace
    CatalogFk { fk_table: 3381, pk_table: 2615, fk_cols: &["stxnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_statistic_ext => pg_authid
    CatalogFk { fk_table: 3381, pk_table: 1260, fk_cols: &["stxowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_statistic_ext => pg_attribute
    CatalogFk { fk_table: 3381, pk_table: 1249, fk_cols: &["stxrelid", "stxkeys"], pk_cols: &["attrelid", "attnum"], is_array: true, is_opt: false },
    // pg_statistic_ext_data => pg_statistic_ext
    CatalogFk { fk_table: 3429, pk_table: 3381, fk_cols: &["stxoid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_rewrite => pg_class
    CatalogFk { fk_table: 2618, pk_table: 1259, fk_cols: &["ev_class"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_trigger => pg_class
    CatalogFk { fk_table: 2620, pk_table: 1259, fk_cols: &["tgrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_trigger => pg_trigger
    CatalogFk { fk_table: 2620, pk_table: 2620, fk_cols: &["tgparentid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_trigger => pg_proc
    CatalogFk { fk_table: 2620, pk_table: 1255, fk_cols: &["tgfoid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_trigger => pg_class
    CatalogFk { fk_table: 2620, pk_table: 1259, fk_cols: &["tgconstrrelid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_trigger => pg_class
    CatalogFk { fk_table: 2620, pk_table: 1259, fk_cols: &["tgconstrindid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_trigger => pg_constraint
    CatalogFk { fk_table: 2620, pk_table: 2606, fk_cols: &["tgconstraint"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_trigger => pg_attribute
    CatalogFk { fk_table: 2620, pk_table: 1249, fk_cols: &["tgrelid", "tgattr"], pk_cols: &["attrelid", "attnum"], is_array: true, is_opt: false },
    // pg_event_trigger => pg_authid
    CatalogFk { fk_table: 3466, pk_table: 1260, fk_cols: &["evtowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_event_trigger => pg_proc
    CatalogFk { fk_table: 3466, pk_table: 1255, fk_cols: &["evtfoid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_description => pg_class
    CatalogFk { fk_table: 2609, pk_table: 1259, fk_cols: &["classoid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_cast => pg_type
    CatalogFk { fk_table: 2605, pk_table: 1247, fk_cols: &["castsource"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_cast => pg_type
    CatalogFk { fk_table: 2605, pk_table: 1247, fk_cols: &["casttarget"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_cast => pg_proc
    CatalogFk { fk_table: 2605, pk_table: 1255, fk_cols: &["castfunc"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_enum => pg_type
    CatalogFk { fk_table: 3501, pk_table: 1247, fk_cols: &["enumtypid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_namespace => pg_authid
    CatalogFk { fk_table: 2615, pk_table: 1260, fk_cols: &["nspowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_conversion => pg_namespace
    CatalogFk { fk_table: 2607, pk_table: 2615, fk_cols: &["connamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_conversion => pg_authid
    CatalogFk { fk_table: 2607, pk_table: 1260, fk_cols: &["conowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_conversion => pg_proc
    CatalogFk { fk_table: 2607, pk_table: 1255, fk_cols: &["conproc"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_depend => pg_class
    CatalogFk { fk_table: 2608, pk_table: 1259, fk_cols: &["classid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_depend => pg_class
    CatalogFk { fk_table: 2608, pk_table: 1259, fk_cols: &["refclassid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_database => pg_authid
    CatalogFk { fk_table: 1262, pk_table: 1260, fk_cols: &["datdba"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_database => pg_tablespace
    CatalogFk { fk_table: 1262, pk_table: 1213, fk_cols: &["dattablespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_db_role_setting => pg_database
    CatalogFk { fk_table: 2964, pk_table: 1262, fk_cols: &["setdatabase"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_db_role_setting => pg_authid
    CatalogFk { fk_table: 2964, pk_table: 1260, fk_cols: &["setrole"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_tablespace => pg_authid
    CatalogFk { fk_table: 1213, pk_table: 1260, fk_cols: &["spcowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_auth_members => pg_authid
    CatalogFk { fk_table: 1261, pk_table: 1260, fk_cols: &["roleid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_auth_members => pg_authid
    CatalogFk { fk_table: 1261, pk_table: 1260, fk_cols: &["member"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_auth_members => pg_authid
    CatalogFk { fk_table: 1261, pk_table: 1260, fk_cols: &["grantor"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_shdepend => pg_database
    CatalogFk { fk_table: 1214, pk_table: 1262, fk_cols: &["dbid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_shdepend => pg_class
    CatalogFk { fk_table: 1214, pk_table: 1259, fk_cols: &["classid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_shdepend => pg_class
    CatalogFk { fk_table: 1214, pk_table: 1259, fk_cols: &["refclassid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_shdescription => pg_class
    CatalogFk { fk_table: 2396, pk_table: 1259, fk_cols: &["classoid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_config => pg_namespace
    CatalogFk { fk_table: 3602, pk_table: 2615, fk_cols: &["cfgnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_config => pg_authid
    CatalogFk { fk_table: 3602, pk_table: 1260, fk_cols: &["cfgowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_config => pg_ts_parser
    CatalogFk { fk_table: 3602, pk_table: 3601, fk_cols: &["cfgparser"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_config_map => pg_ts_config
    CatalogFk { fk_table: 3603, pk_table: 3602, fk_cols: &["mapcfg"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_config_map => pg_ts_dict
    CatalogFk { fk_table: 3603, pk_table: 3600, fk_cols: &["mapdict"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_dict => pg_namespace
    CatalogFk { fk_table: 3600, pk_table: 2615, fk_cols: &["dictnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_dict => pg_authid
    CatalogFk { fk_table: 3600, pk_table: 1260, fk_cols: &["dictowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_dict => pg_ts_template
    CatalogFk { fk_table: 3600, pk_table: 3764, fk_cols: &["dicttemplate"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_parser => pg_namespace
    CatalogFk { fk_table: 3601, pk_table: 2615, fk_cols: &["prsnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_parser => pg_proc
    CatalogFk { fk_table: 3601, pk_table: 1255, fk_cols: &["prsstart"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_parser => pg_proc
    CatalogFk { fk_table: 3601, pk_table: 1255, fk_cols: &["prstoken"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_parser => pg_proc
    CatalogFk { fk_table: 3601, pk_table: 1255, fk_cols: &["prsend"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_parser => pg_proc
    CatalogFk { fk_table: 3601, pk_table: 1255, fk_cols: &["prsheadline"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_ts_parser => pg_proc
    CatalogFk { fk_table: 3601, pk_table: 1255, fk_cols: &["prslextype"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_template => pg_namespace
    CatalogFk { fk_table: 3764, pk_table: 2615, fk_cols: &["tmplnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_ts_template => pg_proc
    CatalogFk { fk_table: 3764, pk_table: 1255, fk_cols: &["tmplinit"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_ts_template => pg_proc
    CatalogFk { fk_table: 3764, pk_table: 1255, fk_cols: &["tmpllexize"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_extension => pg_authid
    CatalogFk { fk_table: 3079, pk_table: 1260, fk_cols: &["extowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_extension => pg_namespace
    CatalogFk { fk_table: 3079, pk_table: 2615, fk_cols: &["extnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_extension => pg_class
    CatalogFk { fk_table: 3079, pk_table: 1259, fk_cols: &["extconfig"], pk_cols: &["oid"], is_array: true, is_opt: false },
    // pg_foreign_data_wrapper => pg_authid
    CatalogFk { fk_table: 2328, pk_table: 1260, fk_cols: &["fdwowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_foreign_data_wrapper => pg_proc
    CatalogFk { fk_table: 2328, pk_table: 1255, fk_cols: &["fdwhandler"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_foreign_data_wrapper => pg_proc
    CatalogFk { fk_table: 2328, pk_table: 1255, fk_cols: &["fdwvalidator"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_foreign_server => pg_authid
    CatalogFk { fk_table: 1417, pk_table: 1260, fk_cols: &["srvowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_foreign_server => pg_foreign_data_wrapper
    CatalogFk { fk_table: 1417, pk_table: 2328, fk_cols: &["srvfdw"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_user_mapping => pg_authid
    CatalogFk { fk_table: 1418, pk_table: 1260, fk_cols: &["umuser"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_user_mapping => pg_foreign_server
    CatalogFk { fk_table: 1418, pk_table: 1417, fk_cols: &["umserver"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_foreign_table => pg_class
    CatalogFk { fk_table: 3118, pk_table: 1259, fk_cols: &["ftrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_foreign_table => pg_foreign_server
    CatalogFk { fk_table: 3118, pk_table: 1417, fk_cols: &["ftserver"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_policy => pg_class
    CatalogFk { fk_table: 3256, pk_table: 1259, fk_cols: &["polrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_policy => pg_authid
    CatalogFk { fk_table: 3256, pk_table: 1260, fk_cols: &["polroles"], pk_cols: &["oid"], is_array: true, is_opt: true },
    // pg_default_acl => pg_authid
    CatalogFk { fk_table: 826, pk_table: 1260, fk_cols: &["defaclrole"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_default_acl => pg_namespace
    CatalogFk { fk_table: 826, pk_table: 2615, fk_cols: &["defaclnamespace"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_init_privs => pg_class
    CatalogFk { fk_table: 3394, pk_table: 1259, fk_cols: &["classoid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_seclabel => pg_class
    CatalogFk { fk_table: 3596, pk_table: 1259, fk_cols: &["classoid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_shseclabel => pg_class
    CatalogFk { fk_table: 3592, pk_table: 1259, fk_cols: &["classoid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_collation => pg_namespace
    CatalogFk { fk_table: 3456, pk_table: 2615, fk_cols: &["collnamespace"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_collation => pg_authid
    CatalogFk { fk_table: 3456, pk_table: 1260, fk_cols: &["collowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_partitioned_table => pg_class
    CatalogFk { fk_table: 3350, pk_table: 1259, fk_cols: &["partrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_partitioned_table => pg_class
    CatalogFk { fk_table: 3350, pk_table: 1259, fk_cols: &["partdefid"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_partitioned_table => pg_opclass
    CatalogFk { fk_table: 3350, pk_table: 2616, fk_cols: &["partclass"], pk_cols: &["oid"], is_array: true, is_opt: false },
    // pg_partitioned_table => pg_collation
    CatalogFk { fk_table: 3350, pk_table: 3456, fk_cols: &["partcollation"], pk_cols: &["oid"], is_array: true, is_opt: true },
    // pg_partitioned_table => pg_attribute
    CatalogFk { fk_table: 3350, pk_table: 1249, fk_cols: &["partrelid", "partattrs"], pk_cols: &["attrelid", "attnum"], is_array: true, is_opt: true },
    // pg_range => pg_type
    CatalogFk { fk_table: 3541, pk_table: 1247, fk_cols: &["rngtypid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_range => pg_type
    CatalogFk { fk_table: 3541, pk_table: 1247, fk_cols: &["rngsubtype"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_range => pg_type
    CatalogFk { fk_table: 3541, pk_table: 1247, fk_cols: &["rngmultitypid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_range => pg_collation
    CatalogFk { fk_table: 3541, pk_table: 3456, fk_cols: &["rngcollation"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_range => pg_opclass
    CatalogFk { fk_table: 3541, pk_table: 2616, fk_cols: &["rngsubopc"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_range => pg_proc
    CatalogFk { fk_table: 3541, pk_table: 1255, fk_cols: &["rngcanonical"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_range => pg_proc
    CatalogFk { fk_table: 3541, pk_table: 1255, fk_cols: &["rngsubdiff"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_transform => pg_type
    CatalogFk { fk_table: 3576, pk_table: 1247, fk_cols: &["trftype"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_transform => pg_language
    CatalogFk { fk_table: 3576, pk_table: 2612, fk_cols: &["trflang"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_transform => pg_proc
    CatalogFk { fk_table: 3576, pk_table: 1255, fk_cols: &["trffromsql"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_transform => pg_proc
    CatalogFk { fk_table: 3576, pk_table: 1255, fk_cols: &["trftosql"], pk_cols: &["oid"], is_array: false, is_opt: true },
    // pg_sequence => pg_class
    CatalogFk { fk_table: 2224, pk_table: 1259, fk_cols: &["seqrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_sequence => pg_type
    CatalogFk { fk_table: 2224, pk_table: 1247, fk_cols: &["seqtypid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_publication => pg_authid
    CatalogFk { fk_table: 6104, pk_table: 1260, fk_cols: &["pubowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_publication_namespace => pg_publication
    CatalogFk { fk_table: 6237, pk_table: 6104, fk_cols: &["pnpubid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_publication_namespace => pg_namespace
    CatalogFk { fk_table: 6237, pk_table: 2615, fk_cols: &["pnnspid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_publication_rel => pg_publication
    CatalogFk { fk_table: 6106, pk_table: 6104, fk_cols: &["prpubid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_publication_rel => pg_class
    CatalogFk { fk_table: 6106, pk_table: 1259, fk_cols: &["prrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_subscription => pg_database
    CatalogFk { fk_table: 6100, pk_table: 1262, fk_cols: &["subdbid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_subscription => pg_authid
    CatalogFk { fk_table: 6100, pk_table: 1260, fk_cols: &["subowner"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_subscription_rel => pg_subscription
    CatalogFk { fk_table: 6102, pk_table: 6100, fk_cols: &["srsubid"], pk_cols: &["oid"], is_array: false, is_opt: false },
    // pg_subscription_rel => pg_class
    CatalogFk { fk_table: 6102, pk_table: 1259, fk_cols: &["srrelid"], pk_cols: &["oid"], is_array: false, is_opt: false },
];
