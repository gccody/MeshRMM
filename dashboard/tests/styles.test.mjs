import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

const surfaces = await readFile(new URL("../src/styles/surfaces.css", import.meta.url), "utf8");

// `selector` without its :where() parts, which add nothing to its weight.
function weighted(selector) {
  let kept = "";
  for (let at = 0; at < selector.length; at += 1) {
    if (!selector.startsWith(":where(", at)) {
      kept += selector[at];
      continue;
    }
    let depth = 0;
    do {
      if (selector[at] === "(") depth += 1;
      if (selector[at] === ")") depth -= 1;
      at += 1;
    } while (depth > 0 || selector[at - 1] !== ")");
    at -= 1;
  }
  return kept;
}

test("a status class on a line in a table cell keeps its color", () => {
  const rules = [...surfaces.replace(/\/\*.*?\*\//gsu, "").matchAll(/([^{}]+)\{([^{}]*)\}/gu)];
  // The rules for every such line, whatever its class.
  const general = rules.filter(([, selector, body]) => /td > span(?!\.)/u.test(selector) && /(?<!-)color:/u.test(body));
  assert.equal(general.length, 1);
  assert.doesNotMatch(weighted(general[0][1]), /[.#[]/u, "a class such as .form-error must win over it");
});
