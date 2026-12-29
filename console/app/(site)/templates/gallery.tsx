// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { Tabs } from "@base-ui/react/tabs";
import { Boxes, GitPullRequest, ReceiptText } from "lucide-react";
import { starters } from "@/lib/starters";

const icons = [ReceiptText, GitPullRequest, Boxes];

export function Gallery({
  panels,
}: {
  panels: Record<string, React.ReactNode>;
}) {
  return (
    <Tabs.Root defaultValue={starters[0].id} className="starter-gallery">
      <Tabs.List aria-label="Starter databases">
        {starters.map(({ name, id }, index) => {
          const Icon = icons[index];
          return (
            <Tabs.Tab key={id} value={id}>
              <Icon size={18} />
              {name}
            </Tabs.Tab>
          );
        })}
      </Tabs.List>
      {starters.map(({ id }) => (
        <Tabs.Panel key={id} value={id}>
          {panels[id]}
        </Tabs.Panel>
      ))}
    </Tabs.Root>
  );
}
