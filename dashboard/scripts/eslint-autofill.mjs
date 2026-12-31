// The meshrmm/autofill rule: a field a password manager could fill in is either
// one it should fill in, by its autoComplete, or carries the attributes from
// lib/autofill.ts that tell password managers to leave it alone.
const FILLED_IN_TYPES = new Set(["text", "email", "password", "tel", "url"]);

// Not "new-password": 1Password still fills in the saved login there.
const LOGIN_FIELDS = new Set(["username", "current-password", "one-time-code", "name"]);

const MARKS = /\bNOT_A_LOGIN_(FIELD|PASSWORD)\b/u;

export default {
  meta: {
    type: "problem",
    schema: [],
    messages: {
      unmarked: "Password managers may fill in this field. Spread NOT_A_LOGIN_FIELD or NOT_A_LOGIN_PASSWORD from lib/autofill.ts, or give it the autoComplete of a login field.",
    },
  },
  create(context) {
    return {
      JSXOpeningElement(node) {
        const element = node.name.name;
        if (element !== "input" && element !== "textarea") return;
        const attribute = (name) => node.attributes.find((each) => each.type === "JSXAttribute" && each.name.name === name);
        const type = element === "input" && attribute("type");
        // A type that isn't a plain string could be any of them.
        if (type && type.value?.type === "Literal" && !FILLED_IN_TYPES.has(type.value.value)) return;
        if (LOGIN_FIELDS.has(attribute("autoComplete")?.value?.value)) return;
        if (node.attributes.some((each) => each.type === "JSXSpreadAttribute" && MARKS.test(context.sourceCode.getText(each)))) return;
        context.report({ node, messageId: "unmarked" });
      },
    };
  },
};
