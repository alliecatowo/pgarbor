// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
export async function checkPicker(page, layout) {
  const lab = page.getByRole("region", { name: "Choose snapshot columns" });
  const load = (data) =>
    lab
      .locator("input[type=file]")
      .setInputFiles({
        name: "columns.json",
        mimeType: "application/json",
        buffer: Buffer.from(JSON.stringify(data)),
      });
  const columns = [
    {
      table: "customers",
      columns: [
        { name: "id", type: "integer", key: true },
        { name: "email", type: "text", key: false },
      ],
    },
    {
      table: "orders",
      columns: [
        { name: "units", type: "integer", key: false },
        { name: "receipt", type: null, key: false },
      ],
    },
  ];
  await load(columns);
  await expect(lab.getByLabel("customers.id")).toBeDisabled();
  await expect(lab.getByLabel("customers.email")).not.toBeChecked();
  await expect(lab.getByLabel("orders.receipt")).toBeDisabled();
  await expect(lab.locator("pre")).toHaveCount(0);
  await lab.getByLabel("orders.units").check();
  await expect(lab.locator("pre")).toHaveText(
    "--columns customers=id --columns orders=units",
  );
  await layout();
  await lab.getByRole("button", { name: "Reset to primary keys" }).click();
  await expect(lab.locator("pre")).toHaveCount(0);
  await load([{ ...columns[0], table: "orders;whoami" }]);
  await expect(lab.getByRole("alert")).toBeVisible();
  await expect(lab.getByRole("checkbox")).toHaveCount(0);
  await layout();
}
