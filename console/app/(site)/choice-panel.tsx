// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState, type ReactNode } from "react";
export function ChoicePanel({
  title,
  choices,
}: {
  title: string;
  choices: { label: string; body: ReactNode }[];
}) {
  const [selected, setSelected] = useState(0);
  return (
    <section className="price-model choice-panel">
      <h2>{title}</h2>
      <div role="group" aria-label={title}>
        {choices.map(({ label }, index) => (
          <button
            key={label}
            type="button"
            aria-pressed={selected === index}
            onClick={() => setSelected(index)}
          >
            {label}
          </button>
        ))}
      </div>
      <div aria-live="polite">{choices[selected].body}</div>
    </section>
  );
}
