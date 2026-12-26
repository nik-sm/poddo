# Database

`podly db` stores keys and values in a folder. Several processes and machines can use it at once, without a server. It does not need Podman.

```text
 read a snapshot ──► prepare a change ──► commit ──┬──► committed as the next revision
                                                   └──► conflict: another writer was first. Read again
```

**It is new and never deletes old revisions.** Use it for small amounts of important data, not for frequent updates. A read returns one consistent revision, which may not be the latest.

## 1. Create and use a database

```sh
podly db init ./stock
podly db put ./stock apples 12
podly db put ./stock oranges 8
podly db get ./stock apples            # 12
podly db list ./stock --values
```

Keys and values are arbitrary bytes. A slash in a key, as in `east/apples`, has no special meaning.

Each successful write adds a **revision**, even if no value changes. A **version** is the database ID plus the revision.

```sh
podly db delete ./stock oranges
podly db status ./stock                # Visible version 8503…:3 (1 keys)
podly db history ./stock               # the number of changes in each revision, without keys or values
podly db check ./stock                 # validate every record
```

## 2. Change several keys together

A transaction applies all of its changes or none. Readers never see a partial transaction.

```sh
podly db transaction ./stock <<'JSON'
[
  {"delete": "apples"},
  {"put": ["east/apples", "12"]},
  {"put": ["west/apples", "0"]}
]
JSON
```

## 3. Update based on what you read

If a change depends on values you read, pass the version you read with `--if-version`. If the database has changed since, nothing is written and the exit code is 6.

```sh
version=$(podly db list ./stock --json | jq -r .version)
podly db transaction ./stock --if-version "$version" <<'JSON'
[{"put": ["east/apples", "9"]}, {"put": ["west/apples", "3"]}]
JSON
```

If another writer commits between the check and the write, the result is `conflict` with exit code 4, and nothing is written. In both cases, read again and retry.

## 4. After a crash or timeout

A write can succeed even if the command is interrupted before it reports the result. Podly therefore saves each write as an **attempt** in `attempts/` before sending it, and prints its name. To know the name in advance, set it with `--attempt`.

```sh
podly db put ./stock pears 4 --attempt delivery-42
podly db resolve ./stock delivery-42           # check the outcome
podly db resolve ./stock delivery-42 --retry   # send the same attempt again
```

| Outcome | Meaning |
|---|---|
| `committed` | The write was applied once. Later writes may have changed the values again |
| `conflict` | The write was not applied and never will be. Read again and use a new attempt name |
| `unknown` | The outcome is not known yet. Keep the attempt and run `resolve` again, or add `--retry` |

- Retrying an attempt never applies it twice. Running `put` again creates a new write.
- Do not reuse an attempt name.
- `--prepare-only` saves an attempt without sending it.

## 5. Use it in scripts

Use `--json` and check the exit code.

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Error, such as a damaged or wrong database |
| 2 | Invalid command line |
| 3 | Key not found |
| 4 | Conflict |
| 5 | Unknown |
| 6 | The version does not match `--if-version` |

- If the output of a write is missing or incomplete, treat the outcome as unknown.
- Revisions are strings in JSON. Bytes that are not UTF-8 appear as `{"hex": "00ff"}`. Input accepts the same form.
- `--stdin` reads a value from standard input. `--raw` prints a value without a newline. `--key-hex` takes a key in hex.
- `--id ID`, with the ID printed by `init`, makes a command fail if a different database is at that path.
- A transaction can contain up to 65,536 keys and 16 MiB.

## Security and file access

- **Data is stored unencrypted,** including deleted values and the files in `attempts/`. Command arguments are also saved in your shell history. Pass secrets with `--stdin`.
- **Do not edit, move or delete files in `data/`.** You can delete an attempt once you know its outcome.
- **Use the same user on all machines.** `attempts/` must be private to that user.

## Is the filesystem suitable?

Local Linux and macOS disks are suitable. A shared filesystem must support exclusive hard links across machines, and its server must not lose data it has confirmed.

- NFS 4.2 with the `sync` export option works in our tests. See the [setup example](nfs.md).
- SMB does not work. An NFS export with `async` can lose commits in a power failure.
- For other filesystems, run the [two-machine test](../verification/database/shares/README.md#test-an-actual-share) first.

The [library guide](../crates/podly-db/README.md) describes the exact requirements, the file format and the Rust API.
