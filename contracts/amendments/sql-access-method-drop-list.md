# Amendment: DROP ACCESS METHOD lists

The parsed and bound DROP ACCESS METHOD statements carry an ordered list of names
instead of a single name. The catalog checks each existing method with
PostgreSQL's superuser ownership requirement and drops the resolved set under the
requested IF EXISTS and drop behavior.
