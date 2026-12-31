// For every text field that isn't part of signing in to MeshRMM or the
// person's own details. Password managers otherwise take one for the login's
// username, or fill in the person's name or email address. They ignore
// autocomplete="off", so each has its own attribute: 1Password, LastPass,
// Bitwarden and Dashlane. ESLint's meshrmm/autofill rule asks for these.
export const NOT_A_LOGIN_FIELD = {
  autoComplete: "off",
  "data-1p-ignore": "true",
  "data-lpignore": "true",
  "data-bwignore": "true",
  "data-form-type": "other",
} as const;

// For a password or other secret that isn't the person's MeshRMM password,
// such as a certificate's. Browsers fill the saved login into a password field
// with autocomplete="off", but not into one for a new password. 1Password does
// that too, and offers to sign in, unless it's told to ignore the field.
export const NOT_A_LOGIN_PASSWORD = {
  ...NOT_A_LOGIN_FIELD,
  autoComplete: "new-password",
} as const;
