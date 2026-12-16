import type { KeyboardEvent, ReactNode } from "react";
import { tabForKey } from "../settings/general-settings";

type CategoryProps<Id extends string> = {
  label: string;
  idPrefix: string;
  tabs: readonly { id: Id; label: string }[];
  selected: Id;
  onSelect: (id: Id) => void;
};

// A page of categories, such as Settings: the categories as tabs beside the
// chosen one's panel, in a column on wide screens and a row on narrow ones.
// Everything in `children` goes in the panel's column, however many
// elements it is, so a category saved on its own can sit outside a page's
// form. Each panel is a role="tabpanel" with the id `${idPrefix}-${id}`.
export function CategoryPage<Id extends string>({ children, ...tabs }: CategoryProps<Id> & { children: ReactNode }) {
  return (
    <div className="settings-page">
      <CategoryTabs {...tabs} />
      <div className="settings-content">{children}</div>
    </div>
  );
}

function CategoryTabs<Id extends string>({ label, idPrefix, tabs, selected, onSelect }: CategoryProps<Id>) {
  const onKeyDown = (index: number) => (event: KeyboardEvent<HTMLButtonElement>) => {
    const target = tabForKey(index, tabs.length, event.key);
    if (target === null) return;
    event.preventDefault();
    const next = tabs[target].id;
    onSelect(next);
    document.getElementById(`${idPrefix}-tab-${next}`)?.focus();
  };
  return (
    <div className="settings-categories" role="tablist" aria-label={label} aria-orientation="vertical">
      {tabs.map((tab, index) => (
        <button
          key={tab.id}
          type="button"
          role="tab"
          id={`${idPrefix}-tab-${tab.id}`}
          aria-controls={`${idPrefix}-${tab.id}`}
          aria-selected={selected === tab.id}
          tabIndex={selected === tab.id ? 0 : -1}
          onClick={() => onSelect(tab.id)}
          onKeyDown={onKeyDown(index)}
        >{tab.label}</button>
      ))}
    </div>
  );
}
