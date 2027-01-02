// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { session } from "@/lib/browser-session";
import type { Result } from "@/components/result-view";

export const schema = {
  shows: ["id", "artist", "stage_id", "price", "sold"],
  stages: ["id", "name"],
};
export const lessons = [
  {
    title: "Filter",
    goal: "Which shows sold at least 50 tickets?",
    task: "Return artist and sold, highest sales first. Include the show with exactly 50 sales.",
    hint: "Add WHERE sold >= 50 before ORDER BY. DESC puts the highest value first.",
    starter: "SELECT artist, sold\nFROM shows\nORDER BY sold DESC;",
    answer:
      "SELECT artist, sold\nFROM shows\nWHERE sold >= 50\nORDER BY sold DESC;",
  },
  {
    title: "Join",
    goal: "Who plays the Harbor stage?",
    task: "Return artist and stage name for Harbor only. Sort by artist from A to Z.",
    hint: "Join stages.id to shows.stage_id. Filter on stages.name and order by artist.",
    starter: "SELECT artist, stage_id\nFROM shows\nORDER BY artist;",
    answer:
      "SELECT artist, stages.name\nFROM shows\nJOIN stages ON stages.id = shows.stage_id\nWHERE stages.name = 'Harbor'\nORDER BY artist;",
  },
  {
    title: "Aggregate",
    goal: "Which stage earned the most?",
    task: "Return each stage name and its total ticket revenue in dollars. Put the highest total first.",
    hint: "Multiply price by sold inside SUM. Group by stage name and order by the sum descending.",
    starter:
      "SELECT stages.name, price * sold AS revenue\nFROM shows\nJOIN stages ON stages.id = shows.stage_id;",
    answer:
      "SELECT stages.name, SUM(price * sold) AS revenue\nFROM shows\nJOIN stages ON stages.id = shows.stage_id\nGROUP BY stages.name\nORDER BY revenue DESC;",
  },
  {
    title: "Update",
    goal: "Raise prices without touching main",
    task: "Increase each Harbor show’s price by $5 on the practice branch. Keep all other shows unchanged. We’ll read both branches after your update.",
    hint: "Use price + 5 and restrict the UPDATE to stage_id = 1. Returning calculated prices with SELECT alone leaves the stored prices unchanged.",
    starter: "UPDATE shows\nSET price = price\nWHERE stage_id = 1;",
    answer: "UPDATE shows\nSET price = price + 5\nWHERE stage_id = 1;",
    write: true,
  },
];

const fixtures = [
  "(1,'Sol',1,25,80),(2,'Juniper',2,40,50),(3,'Echo',1,30,32),(4,'Delta',2,20,75)",
  "(1,'Sol',2,10,29),(2,'Juniper',1,45,76),(3,'Echo',2,30,55),(4,'Delta',1,18,50)",
];
export const setup = `CREATE TABLE stages(id int PRIMARY KEY, name text);
INSERT INTO stages VALUES (1,'Harbor'),(2,'Grove');
CREATE TABLE shows(id int PRIMARY KEY, artist text,
  stage_id int REFERENCES stages(id), price int, sold int);
INSERT INTO shows VALUES `;
export const seed = setup + fixtures[0] + ";";
const inspect = "SELECT * FROM shows ORDER BY id";
const same = (a: Result, b: Result) =>
  a.total === b.total && JSON.stringify(a.rows) === JSON.stringify(b.rows);

export async function grade(index: number, sql: string, signal: AbortSignal) {
  const lesson = lessons[index];
  async function check(values: string) {
    return session(signal, async (send) => {
      async function query(sql: string, branch?: string) {
        const response = await send({ sql, branch });
        if (response.txn !== "I")
          throw Error("Finish the transaction with COMMIT or ROLLBACK.");
        const result = response.results?.at(-1);
        if (!result) throw Error("Enter a SQL statement.");
        return result;
      }
      await send({ start: true, blank: true, sql: setup + values + ";" });
      const original = await query(inspect);
      if ((await send({ fork: "practice" })).active !== "practice")
        throw Error("Could not isolate the exercise.");
      const draft = await query(sql);
      const actual = lesson.write ? await query(inspect) : draft;
      const main = await query(inspect, "main");
      if (!same(main, original))
        throw Error("The source changed. Run again with a fresh branch.");
      if ((await send({ fork: "solution" })).active !== "solution")
        throw Error("Could not check the solution.");
      const answer = await query(lesson.answer);
      const expected = lesson.write ? await query(inspect) : answer;
      return { actual, expected, main, match: same(actual, expected) };
    });
  }
  const first = await check(fixtures[0]);
  const second = first.match ? await check(fixtures[1]) : null;
  if (second && !second.match)
    return { ...second, alternate: true, passed: false };
  return { ...first, alternate: false, passed: !!second };
}
