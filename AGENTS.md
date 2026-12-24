# MeshRMM agent instructions

## Project status

MeshRMM is not production ready; it is still in heavy development. There are no
customers or production deployments to protect. Do not preserve backwards
compatibility for its own sake: change or remove APIs, wire protocols and
configuration formats freely when that yields a cleaner design. Do not add
compatibility shims, deprecation paths, or fallbacks for old versions unless
explicitly asked.

## The database is frozen

Beta servers keep their data, so every release must upgrade the database of the
ones before it, from 0.8.1 on:

- Never edit a migration that a release shipped, not even its comments: servers
  refuse to start on a database that had it applied as it was. CI checks this.
- Put every schema change in a new migration with the next number, in both
  `server/migrations/sqlite` and `server/migrations/postgres`. Fill new columns
  where an empty one would mean something else to the server.
- Values the server stores in the database or its data directory, such as JSON,
  encrypted values and the instance key, must stay readable, or be converted.
- See "Database migrations" in `docs/development.md`.
