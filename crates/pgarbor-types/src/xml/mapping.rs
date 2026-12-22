//! The text of the SQL/XML mapping functions (`table_to_xml` and friends; PG `xml.c`): root
//! elements, rows and the XML Schema documents that describe them. Running the queries is the
//! executor's job.

use super::map_name;

/// A dotted type name: each given part mapped to an XML name, periods escaped.
pub fn multipart_name(parts: &[&str]) -> String {
    parts.iter().map(|p| map_name(p, true, true)).collect::<Vec<_>>().join(".")
}

/// The start tag of a mapping element. `top_level` declares the namespaces; `with_schema` adds the
/// reference to an inline schema.
pub fn root_start(out: &mut String, name: &str, with_schema: bool, targetns: &str, top_level: bool) {
    out.push('<');
    out.push_str(name);
    if top_level {
        out.push_str(" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"");
        if !targetns.is_empty() {
            out.push_str(&format!(" xmlns=\"{targetns}\""));
        }
    }
    if with_schema {
        if targetns.is_empty() {
            out.push_str(" xsi:noNamespaceSchemaLocation=\"#\"");
        } else {
            out.push_str(&format!(" xsi:schemaLocation=\"{targetns} #\""));
        }
    }
    out.push_str(">\n");
}

pub fn root_end(out: &mut String, name: &str) {
    out.push_str(&format!("</{name}>\n"));
}

/// One row. `values` are (element name, escaped value or `None` for null). As a forest each row is
/// an element named `table` (or `row`); otherwise it is a `<row>`.
pub fn row(
    out: &mut String,
    table: Option<&str>,
    values: &[(String, Option<String>)],
    nulls: bool,
    tableforest: bool,
    targetns: &str,
    top_level: bool,
) {
    let name = table.unwrap_or("row");
    if tableforest {
        root_start(out, name, false, targetns, top_level);
    } else {
        out.push_str("<row>\n");
    }
    for (column, value) in values {
        match value {
            Some(v) => out.push_str(&format!("  <{column}>{v}</{column}>\n")),
            None if nulls => out.push_str(&format!("  <{column} xsi:nil=\"true\"/>\n")),
            None => {}
        }
    }
    if tableforest {
        root_end(out, name);
        out.push('\n');
    } else {
        out.push_str("</row>\n\n");
    }
}

pub fn schema_start(targetns: &str) -> String {
    let mut out = String::from("<xsd:schema\n    xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\"");
    if !targetns.is_empty() {
        out.push_str(&format!("\n    targetNamespace=\"{targetns}\"\n    elementFormDefault=\"qualified\""));
    }
    out.push_str(">\n\n");
    out
}

pub const SCHEMA_END: &str = "</xsd:schema>";

/// How one SQL type is declared in a mapping schema.
#[derive(Clone, Debug)]
pub struct SchemaType {
    pub oid: u32,
    pub database: String,
    pub namespace: String,
    pub name: String,
    /// The base type of a domain.
    pub base: Option<Box<SchemaType>>,
}

impl SchemaType {
    /// PG `map_sql_type_to_xml_name` (the mapping functions never pass a typmod).
    pub fn xml_name(&self) -> String {
        use crate::oids;
        let fixed = match self.oid {
            oids::BPCHAR => "CHAR",
            oids::VARCHAR => "VARCHAR",
            oids::NUMERIC => "NUMERIC",
            oids::INT4 => "INTEGER",
            oids::INT2 => "SMALLINT",
            oids::INT8 => "BIGINT",
            oids::FLOAT4 => "REAL",
            oids::FLOAT8 => "DOUBLE",
            oids::BOOL => "BOOLEAN",
            oids::TIME => "TIME",
            oids::TIMETZ => "TIME_WTZ",
            oids::TIMESTAMP => "TIMESTAMP",
            oids::TIMESTAMPTZ => "TIMESTAMP_WTZ",
            oids::DATE => "DATE",
            oids::XML => "XML",
            _ => {
                let kind = if self.base.is_some() { "Domain" } else { "UDT" };
                return multipart_name(&[kind, &self.database, &self.namespace, &self.name]);
            }
        };
        fixed.to_string()
    }

    /// The type's definition, with the blank line that follows it (PG `map_sql_type_to_xmlschema_type`).
    pub fn definition(&self, binary_hex: bool) -> String {
        use crate::oids;
        if self.oid == oids::XML {
            return "<xsd:complexType mixed=\"true\">\n  <xsd:sequence>\n    <xsd:any name=\"element\" minOccurs=\"0\" \
                    maxOccurs=\"unbounded\" processContents=\"skip\"/>\n  </xsd:sequence>\n</xsd:complexType>\n\n"
                .to_string();
        }
        let restriction = |base: &str, inner: &str| format!("  <xsd:restriction base=\"{base}\">{inner}</xsd:restriction>\n");
        let pattern = |base: &str, p: &str| restriction(base, &format!("\n    <xsd:pattern value=\"{p}\"/>\n  "));
        let integer = |base: &str, min: i64, max: i64| {
            restriction(base, &format!("\n    <xsd:maxInclusive value=\"{max}\"/>\n    <xsd:minInclusive value=\"{min}\"/>\n  "))
        };
        const TIME: &str = r"\p{Nd}{2}:\p{Nd}{2}:\p{Nd}{2}(.\p{Nd}+)?";
        const DATE: &str = r"\p{Nd}{4}-\p{Nd}{2}-\p{Nd}{2}";
        const ZONE: &str = r"(\+|-)\p{Nd}{2}:\p{Nd}{2}";
        let body = match self.oid {
            oids::BPCHAR | oids::VARCHAR | oids::TEXT => restriction("xsd:string", "\n  "),
            oids::BYTEA => restriction(if binary_hex { "xsd:hexBinary" } else { "xsd:base64Binary" }, "\n  "),
            oids::INT2 => integer("xsd:short", i16::MIN.into(), i16::MAX.into()),
            oids::INT4 => integer("xsd:int", i32::MIN.into(), i32::MAX.into()),
            oids::INT8 => integer("xsd:long", i64::MIN, i64::MAX),
            oids::FLOAT4 => restriction("xsd:float", ""),
            oids::FLOAT8 => restriction("xsd:double", ""),
            oids::BOOL => restriction("xsd:boolean", ""),
            oids::TIME => pattern("xsd:time", TIME),
            oids::TIMETZ => pattern("xsd:time", &format!("{TIME}{ZONE}")),
            oids::TIMESTAMP => pattern("xsd:dateTime", &format!("{DATE}T{TIME}")),
            oids::TIMESTAMPTZ => pattern("xsd:dateTime", &format!("{DATE}T{TIME}{ZONE}")),
            oids::DATE => pattern("xsd:date", DATE),
            _ => match &self.base {
                Some(base) => format!("  <xsd:restriction base=\"{}\"/>\n", base.xml_name()),
                None => String::new(),
            },
        };
        format!("<xsd:simpleType name=\"{}\">\n{body}</xsd:simpleType>\n\n", self.xml_name())
    }
}

/// The definitions of the column types, each once in order of first use, then any domain base
/// types not already listed.
pub fn type_definitions(columns: &[SchemaType], binary_hex: bool) -> String {
    let mut types: Vec<&SchemaType> = Vec::new();
    for t in columns {
        if !types.iter().any(|seen| seen.oid == t.oid) {
            types.push(t);
        }
    }
    let bases: Vec<&SchemaType> = types.iter().filter_map(|t| t.base.as_deref()).collect();
    for base in bases {
        if !types.iter().any(|seen| seen.oid == base.oid) {
            types.push(base);
        }
    }
    types.iter().map(|t| t.definition(binary_hex)).collect()
}

/// The row type of one table or query, then (unless a forest) its table type, then the element.
pub fn table_declarations(
    table: Option<(&str, &str, &str)>,
    columns: &[(String, SchemaType)],
    nulls: bool,
    tableforest: bool,
) -> String {
    let (element, row_type, table_type) = match table {
        Some((database, namespace, name)) => (
            map_name(name, true, false),
            multipart_name(&["RowType", database, namespace, name]),
            multipart_name(&["TableType", database, namespace, name]),
        ),
        None => (if tableforest { "row" } else { "table" }.to_string(), "RowType".to_string(), "TableType".to_string()),
    };
    let mut out = format!("<xsd:complexType name=\"{row_type}\">\n  <xsd:sequence>\n");
    let occurs = if nulls { "nillable=\"true\"" } else { "minOccurs=\"0\"" };
    for (column, ty) in columns {
        out.push_str(&format!(
            "    <xsd:element name=\"{}\" type=\"{}\" {occurs}></xsd:element>\n",
            map_name(column, true, false),
            ty.xml_name()
        ));
    }
    out.push_str("  </xsd:sequence>\n</xsd:complexType>\n\n");
    if tableforest {
        out.push_str(&format!("<xsd:element name=\"{element}\" type=\"{row_type}\"/>\n\n"));
    } else {
        out.push_str(&format!(
            "<xsd:complexType name=\"{table_type}\">\n  <xsd:sequence>\n    <xsd:element name=\"row\" type=\"{row_type}\" \
             minOccurs=\"0\" maxOccurs=\"unbounded\"/>\n  </xsd:sequence>\n</xsd:complexType>\n\n\
             <xsd:element name=\"{element}\" type=\"{table_type}\"/>\n\n"
        ));
    }
    out
}

/// The type and element of one schema holding `tables`.
pub fn schema_declarations(database: &str, namespace: &str, tables: &[String], tableforest: bool) -> String {
    let type_name = multipart_name(&["SchemaType", database, namespace]);
    let group = if tableforest { "xsd:sequence" } else { "xsd:all" };
    let mut out = format!("<xsd:complexType name=\"{type_name}\">\n  <{group}>\n");
    for table in tables {
        let element = map_name(table, true, false);
        let (kind, occurs) =
            if tableforest { ("RowType", " minOccurs=\"0\" maxOccurs=\"unbounded\"") } else { ("TableType", "") };
        let ty = multipart_name(&[kind, database, namespace, table]);
        out.push_str(&format!("    <xsd:element name=\"{element}\" type=\"{ty}\"{occurs}/>\n"));
    }
    out.push_str(&format!(
        "  </{group}>\n</xsd:complexType>\n\n<xsd:element name=\"{}\" type=\"{type_name}\"/>\n\n",
        map_name(namespace, true, false)
    ));
    out
}

/// The type and element of the database holding `namespaces`.
pub fn catalog_declarations(database: &str, namespaces: &[String]) -> String {
    let type_name = multipart_name(&["CatalogType", database]);
    let mut out = format!("<xsd:complexType name=\"{type_name}\">\n  <xsd:all>\n");
    for namespace in namespaces {
        let ty = multipart_name(&["SchemaType", database, namespace]);
        out.push_str(&format!("    <xsd:element name=\"{}\" type=\"{ty}\"/>\n", map_name(namespace, true, false)));
    }
    out.push_str(&format!(
        "  </xsd:all>\n</xsd:complexType>\n\n<xsd:element name=\"{}\" type=\"{type_name}\"/>\n\n",
        map_name(database, true, false)
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_declarations_match_postgres() {
        let int4 = SchemaType {
            oid: crate::oids::INT4,
            database: "db".into(),
            namespace: "pg_catalog".into(),
            name: "int4".into(),
            base: None,
        };
        let domain = SchemaType {
            oid: 16400,
            database: "db".into(),
            namespace: "public".into(),
            name: "posint".into(),
            base: Some(Box::new(int4)),
        };
        let definitions = type_definitions(std::slice::from_ref(&domain), false);
        assert!(definitions.starts_with(
            "<xsd:simpleType name=\"Domain.db.public.posint\">\n  <xsd:restriction base=\"INTEGER\"/>\n</xsd:simpleType>\n\n\
             <xsd:simpleType name=\"INTEGER\">\n"
        ));
        assert!(table_declarations(Some(("db", "public", "T 1")), &[("a b".into(), domain)], true, true).ends_with(
            "<xsd:element name=\"a_x0020_b\" type=\"Domain.db.public.posint\" nillable=\"true\"></xsd:element>\n  \
             </xsd:sequence>\n</xsd:complexType>\n\n<xsd:element name=\"T_x0020_1\" type=\"RowType.db.public.T_x0020_1\"/>\n\n"
        ));
    }
}
