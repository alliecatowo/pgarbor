// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const festival = {
  "Explore lineup": "SELECT a.name AS artist, s.name AS stage,\n       sh.starts_at, sh.price\nFROM shows sh\nJOIN artists a ON a.id = sh.artist_id\nJOIN stages s ON s.id = sh.stage_id\nORDER BY sh.starts_at;",
  "Raise ticket prices": "UPDATE shows SET price = price + 5\nWHERE stage_id = 1\nRETURNING id, starts_at, price;",
  "Sales by stage": "SELECT s.name, SUM(t.tickets) AS tickets,\n       SUM(sh.price * t.tickets) AS projected_sales\nFROM sales t JOIN shows sh ON t.show_id = sh.id\nJOIN stages s ON s.id = sh.stage_id\nGROUP BY s.name ORDER BY projected_sales DESC;",
  "Rank the headliners": "SELECT a.name, SUM(t.tickets) AS sold,\n       RANK() OVER (ORDER BY SUM(t.tickets) DESC) AS rank\nFROM artists a JOIN shows sh ON a.id = sh.artist_id\nJOIN sales t ON t.show_id = sh.id\nGROUP BY a.name ORDER BY sold DESC;",
  "Test rollback": "BEGIN;\nDELETE FROM sales;\nSELECT count(*) FROM sales;\nROLLBACK;\nSELECT count(*) FROM sales;",
  "Blank query": ""
};
