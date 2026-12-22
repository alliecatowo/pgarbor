# Amendment: SQL/XML

- `pgarbor-sql` IR: `ExprKind::Xml(XmlExpr)` with `XmlOp`, for `XMLELEMENT`, `XMLFOREST`,
  `XMLCONCAT`, `XMLPI`, `XMLROOT`, `XMLPARSE`, `XMLSERIALIZE` and `IS DOCUMENT`.
- `pgarbor-types`: `IoConfig::xml_binary_hex` (GUC `xmlbinary`).
- No new `Datum` variant: an xml value is its text in `Datum::Text`, as written on input.
