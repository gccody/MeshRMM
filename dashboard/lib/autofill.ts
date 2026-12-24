// For a text field that shares a form with a password but isn't its username,
// such as the name of a new passkey. Password managers otherwise take the text
// field before a password for the username and fill it in. They ignore
// autocomplete="off", so each has its own attribute: 1Password, LastPass,
// Bitwarden and Dashlane.
export const NOT_A_LOGIN_FIELD = {
  autoComplete: "off",
  "data-1p-ignore": "true",
  "data-lpignore": "true",
  "data-bwignore": "true",
  "data-form-type": "other",
} as const;
