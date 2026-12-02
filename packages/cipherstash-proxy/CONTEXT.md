# Proxy

Speaks the PostgreSQL wire protocol to client applications, hands their SQL to EQL Mapper
for type checking and rewriting, encrypts and decrypts column values through ZeroKMS, and
forwards everything to the real database. It owns everything about *connections* and
*ciphertext*; it owns nothing about type inference.

## Language

### Connections and statements

**Connection**:
One client application's TCP connection to Proxy, from startup to termination. All
per-client state hangs off it.
_Avoid_: session — PostgreSQL already owns that word for something else, and this
codebase has used it for both a connection and a single statement.

**Context**:
The mutable state belonging to one connection — its prepared statements, portals,
pending describes and executes, and keyset.
Context owns the correlated transitions of this metadata throughout preparation, execution, failure, and readiness.

**Frontend** / **Backend**:
The two halves of the proxy pipeline by direction of travel: Frontend carries client to
database, Backend carries database to client. These are *not* the PostgreSQL protocol's
frontend/backend roles, and Backend is not the database.

**Statement**:
A type-analysed SQL statement — its param columns, projection columns, literal columns
and PostgreSQL param type OIDs. The parsed AST and EQL Mapper's `TypeCheckedStatement`
are different things; do not call either of them a Statement here.

**Prepared statement**:
A name the client prepared on its connection with Parse, and everything Proxy keeps for it: the Parse that prepared it, its Statement when it touches encrypted columns, its statement metrics scope, whether its SQL is a deallocation, and its schema intent (what executing it does to schema state, which Schema middleware applies once PostgreSQL confirms it).
It lasts until a Close, a Parse that reuses the name, or a `DEALLOCATE` or `DISCARD ALL` that PostgreSQL confirms, and all of it is released together.

**Portal**:
A prepared statement bound to parameter values, ready to execute. Either `Encrypted`,
carrying the analysed statement, or `Passthrough` when nothing in it is encrypted.

**Local preparation**:
Proxy's speculative analysis of a Parse or Bind before PostgreSQL acknowledges it.
Finishing local preparation neither confirms execution nor changes effective connection settings.

**Uncertain statement**:
A statement name whose last unconfirmed Parse or Close was sent in an earlier batch, after which the client has sent a Sync, where one of those changes replaced a statement.
If PostgreSQL rejects or skips the change, the replaced statement survives, so a Bind in the current batch would reach it instead of the statement Proxy expects.
A Bind waits until PostgreSQL confirms or rejects those changes.
A change earlier in the current batch never makes a name uncertain, because PostgreSQL skips the rest of a batch after an error.

**Unconfirmed setting change**:
A change to `CIPHERSTASH.*` settings, or a `DISCARD ALL` or `RESET ALL`, that the client has sent but PostgreSQL has not yet confirmed.
Proxy applies settings only once PostgreSQL confirms them, but PostgreSQL runs every later statement under them.
So a Query or Parse of a statement that needs mapping, or a Bind of one, waits until every earlier setting change is confirmed or rejected.
PostgreSQL answers each without waiting for the client, because a simple Query and a Sync end with readiness and Proxy flushes after an Execute that may change settings.

**Statement metrics scope**:
The measurement window around one statement execution occurrence. A simple Query owns one;
an extended-protocol Execute owns one from its first execution through any suspension and
resumption until completion or failure, while Parse timing belongs to the prepared Statement
and may be attributed to each execution occurrence.
_Avoid_: session (`start_session`, `SessionId` and the
`..._statements_session_duration_seconds` metric all use this sense and are misnamed).

**Passthrough**:
Traffic forwarded without encryption or rewriting. Mapping disabled by configuration
forwards the whole connection. Otherwise each statement's **route** decides, and a
statement is forwarded only for a named reason: `SET CIPHERSTASH.UNSAFE_DISABLE_MAPPING`
was issued on this connection, EQL Mapper does not type check its kind, it touches no
encrypted column, or the **type-check fallback**. These are not interchangeable.
Name the condition rather than saying "passthrough" alone.

**Route**:
What Proxy does with one statement from a Query or Parse: map it, forward it for a named
reason, or refuse it. Refusing is the default. A failed type check falls back to
forwarding only for a coverage gap (the statement could not be type checked, or an
internal mapper error), only while mapping errors are off, and never in a simple Query with another statement to map.
When encrypted columns are configured, a write never falls back.
A `COPY ... FROM` is not type checked: when encrypted columns are configured, it is forwarded only if every column it fills resolves to a native column.
Each statement in a simple Query is type checked against a **batch view**: the effective schema plus the encryption-neutral DDL of the statements before it.

**Stale route**:
A route chosen against a schema that another connection's committed DDL has since changed.
A prepared statement keeps the route chosen at its Parse, and a transaction routes against the schema pinned when it started, so neither sees a column that became encrypted after that.
Proxy does not route a statement again for this.
For a write, PostgreSQL is the guard: an EQL v3 column is a domain over `jsonb` whose CHECK accepts only an EQL payload, so a plaintext stored through a stale route is rejected.
That check runs only when a value is stored, so it does not guard reads or predicates on a stale route, which is a known limitation.
A stale `SELECT` of the column returns the EQL ciphertext to the client undecrypted, and a stale predicate such as `WHERE secret = $1` sends its plaintext parameter to PostgreSQL, where it matches nothing and may be logged.
`packages/cipherstash-proxy-integration/src/postgres_rejects_plaintext.rs` tests the write guard.

**Connection temporary tables**:
The native temporary tables one connection has created, which the type checker resolves before permanent tables, as `pg_temp` is searched first.
A table is added when PostgreSQL confirms its `CREATE`, and removed by `DROP`, `DISCARD`, `ON COMMIT DROP` at commit, or rollback of the transaction or savepoint that created it.
A bare name that also names a permanent table is ambiguous and does not resolve, because a stale record would otherwise hide the permanent table.
A write that uses it is refused with its own error.
Proxy does not track `SET search_path`, so it assumes PostgreSQL's default of searching `pg_temp` first; a client that moves `pg_temp` later in its search path can make a bare name mean a permanent table Proxy has not loaded.

### Encryption

**Column**:
An encrypted column as this crate sees it — its `Identifier`, its column config, its
resolved PostgreSQL type, and the EQL term shape it takes in the current statement.
_Avoid_: confusing with EQL Mapper's schema/projection columns, or with `DataColumn`
(a value on the wire) and `RowDescriptionField` (a result descriptor).

**Identifier**:
The `table.column` pair that keys the encrypt config. EQL Mapper calls the same thing a
`TableColumn`.

**Encrypt credentials**:
The CipherStash client credentials Proxy authenticates to ZeroKMS with — client id,
client key, default keyset. Read from `[encrypt]` / `CS_ENCRYPT__*`.
_Avoid_: `EncryptConfig`, which currently names this *and* an unrelated struct.

**Column encrypt config**:
The per-column encryption configuration — which columns are encrypted and with which SEM
terms — read from the EQL config table in the *database* at runtime, and reloaded when
DDL is observed.
_Avoid_: `EncryptConfig`; also "encrypt schema", despite `ReloadCommand::EncryptSchema`
naming the reload of this thing.

**Client id**:
Ambiguous — always qualify. The **connection number** is the incrementing counter stamped
on log lines to correlate one connection's traffic. The **CipherStash client id** is the
credential UUID from `CS_ENCRYPT__CLIENT_ID`. They share a name and a field spelling and
are otherwise unrelated.

**Keyset**:
The ZeroKMS collection of keys a workspace encrypts against. Addressed by UUID or by
name, and selectable per connection via `SET CIPHERSTASH.KEYSET_ID` / `KEYSET_NAME`.

**Scoped cipher**:
A cipher bound to exactly one keyset. Cached per keyset, so switching keyset switches
cipher.

**Plaintext**:
A value in its typed, pre-encryption form. The boundary type between PostgreSQL wire
values and ZeroKMS.

**EQL ciphertext**:
An encrypted value in the shape stored in the database. What encryption produces and
decryption consumes.

**Store** / **Query** operation:
The two directions of encryption. Storing writes a value with all its SEM terms; querying
produces only the term needed to match. The statement's EQL term shape decides which.

### Control plane

**`SET CIPHERSTASH.*`**:
Proxy's in-band control API — `KEYSET_ID`, `KEYSET_NAME`, `UNSAFE_DISABLE_MAPPING` — whose effective values come from successfully executed commands, never preparation alone.
Values have PostgreSQL transaction and savepoint scope: session values survive commit, local values end with the transaction, rollback restores earlier values, and successful `DISCARD ALL` resets them.
Successful `RESET` restores the corresponding defaults while remaining subject to transaction and savepoint rollback.

**Effective connection settings**:
The keyset and mapping controls currently applicable to encryption and decryption on one Proxy connection, including any transaction-local overrides; behind a pooler their scope is a security boundary.

**Reload**:
Re-reading authoritative schema state from PostgreSQL after observed DDL. A reload produces
one **committed schema snapshot**; it does not merge Proxy's inferred DDL effects into shared
state.

**Committed schema snapshot**:
An immutable, monotonically versioned pair of database structure and column encryption
metadata loaded from PostgreSQL. The pair is published atomically because a table without its
encryption policy (or an encryption policy without its table) is not a valid observable state.

**Transaction schema overlay**:
The confirmed effects of successful DDL executions in one connection's current transaction.
It is checkpointed by savepoints, restored by `ROLLBACK TO SAVEPOINT`, and discarded by a full
rollback. Parsed or prepared DDL is only intent; it enters the overlay after PostgreSQL reports
successful execution.

**Effective schema**:
The committed schema snapshot pinned when a transaction starts, with that transaction's schema
overlay applied. EQL Mapper type-checks and transforms against this view. An idle connection
adopts the latest committed snapshot before its next transaction.

**Schema publication**:
Atomically replacing the shared committed schema snapshot after the outermost transaction
containing DDL commits and an authoritative catalog reload succeeds. Proxy completes publication
before forwarding `ReadyForQuery(I)`, so a connection opened after readiness observes the new
schema and encryption metadata. Failed publication is fail-closed: the affected connection is
closed without forwarding readiness, and the dirty publication remains eligible for retry.

**Schema middleware**:
The owner of transactional schema state.
Frontend and Backend report protocol lifecycle events; they do not directly change overlays or dirty flags.
The middleware owns DDL detection, the classification of each statement's schema intent, successful-execution activation, savepoint and transaction transitions, effective-schema resolution, and the decision that publication is required.
`Context` keeps each schema intent with its prepared statement and portals, and performs the authoritative reload round trip, while `SchemaManager` coalesces reloads and orders their generations.
See `docs/adr/0001-transaction-aware-schema-middleware.md`.

## Note on `session`

This glossary bans `session` because the code uses it for two different things and
PostgreSQL uses it for a third. The identifiers `SessionId`, `start_session`,
`finish_session` and the Prometheus metric name all still carry it. Read them as
*statement metrics scope*; the doc comments on `Frontend` and `Backend` that say "session
context" mean *connection*.
