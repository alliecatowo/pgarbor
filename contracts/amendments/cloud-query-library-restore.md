# Saved SQL library portability

The owner console supports an encrypted file named `pgarbor-queries.json.age`. Decrypt with the corresponding age identity to read UTF-8 JSON. The envelope has format `pgarbor-saved-queries-v1` and an array named `queries` containing objects with string fields `title` and `statement`. Identifiers, versions, timestamps and database contents stay outside the file. An archive can be previewed without uploading the identity or the file. Use trusted inputs. Encryption alone does not identify the author.

The existing owner-only `POST /api/free/saved-queries` accepts a JSON body with action `restore` and a `queries` array using the same two fields. The console sends only entries selected for restoration. The Next gateway permits up to 1 MiB for this endpoint to accommodate JSON escaping. The usual session, owner and project revision checks apply.

Each restore contains 1–20 entries. Trim title edges and compare titles using SQLite NOCASE. Existing per-entry validity rules apply. A single conditional insert adds new entries with new identifiers at version 1. No query executes. The project revision does not advance. Invalid entries and duplicate incoming titles return 400. A project revision mismatch, existing title or insufficient space returns 409. Success returns 204. A client that loses the response should refresh the library before retrying.

Deploy the Worker before the site. No schema change is required.
