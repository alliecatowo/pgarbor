# Typed XMLTABLE XPath values

`xml::table` retains XPath boolean results as `TableValue::Boolean` until conversion to the destination SQL type. Other results remain `TableValue::Text`. Numeric destination types receive boolean XPath values as `1` or `0`, while text and XML retain their string spelling. A null document suppresses namespace and path evaluation and produces no rows.
