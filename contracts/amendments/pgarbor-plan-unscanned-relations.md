# Privileges of removed scans

- `ResultNode` gains `unscanned: Vec<UnscannedRelation>`: the relations whose scans a constant-false
  `Result` replaced. The executor checks their `SELECT` privileges and opens nothing else.
