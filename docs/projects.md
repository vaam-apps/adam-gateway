# Shared projects: the owner pays

This page is the reference for a call made in a shared project: how the gateway decides that the project's owner pays for it, what
it asks of the ledger, and what it answers when it refuses. It follows ADR-AG-0013 (proposed). It is **off when the file has no
`projects` section**: a call that names a project is then refused with `403 project_refused`.

One rule holds on every path: **a call that names a project is never charged to its sender.** What cannot be checked is refused.

## A call

A project call is a call of the [signed-agent path](../crates/adam-gateway/README.md#signed-agents) with one more header,
`Project-Pledge`: the owner's statement, base64url without padding.

```mermaid
sequenceDiagram
    participant A as Agent
    participant G as Gateway
    participant O as Orchestrator
    participant L as adam-treasury
    participant P as Provider
    A->>G: request, the sender's signed prompt, Project-Pledge
    G->>G: check both signatures of the call (signed_agents.rs)
    G->>O: POST /internal/projects/access {projectId, threadId, subject}
    alt not of the project
        O-->>G: 404
        G-->>A: 403 project_refused
    else no answer
        G-->>A: 503 project_unavailable
    else a member, in a chat of the project
        O-->>G: owner, and the owner's current statement
        G->>L: getBudgetAllowed (project, owner, member, revision, digest)
        opt budget_unset: the ledger does not know this statement
            G->>G: check the statement's signature, and that the owner signed it (project/budget.rs)
            G->>L: setBudget (limits, revision, digest)
            G->>L: getBudgetAllowed
        end
        alt refused
            G-->>A: 402, the run waits
        else allowed
            G->>P: the call
            P-->>G: answer
            G-->>A: answer
            G->>L: recordRawUsage (owner pays, member noted)
        end
    end
```

```mermaid
stateDiagram-v2
    [*] --> NoStatement
    NoStatement --> InForce: the owner signs (setBudget)
    InForce --> InForce: a higher revision
    InForce --> LimitReached: 402 project_limit_reached
    LimitReached --> InForce: a new month, or a higher limit
    InForce --> OwnerExhausted: 402 project_owner_exhausted
    OwnerExhausted --> InForce: the owner adds credit
    InForce --> Ended: a monthly limit of zero
    Ended --> InForce: a higher revision
    InForce --> InForce: handed over, the next owner signs
    InForce --> NoStatement: handed over, not signed yet (blocked, 402 or 403)
```

The header only says which project. The terms are those of the statement the orchestrator holds now, so a limit raised while a run
waited counts at once. The orchestrator says who owns the project; it cannot say who pays, because the gateway checks that the
account it names signed the statement.

## The statement

An untagged `COSE_Sign1` in the form of the prompt envelope, payload attached, for the same audience, with `use` **7**, so neither
passes for the other. The payload is deterministic CBOR:

`["project-pledge/v1", project id, owner's person id, revision, monthly limit, person limit, currency]`

| Field | Rule |
| --- | --- |
| The two ids | UUIDs, 36 characters, lower case |
| `revision` | At least 1, higher than every one before it, and at most 60 seconds ahead of the statement's own time |
| The limits | Millionths of the currency. A person limit of 0 is none; a monthly limit of 0 ends the statement |
| `currency` | Three capital letters |

It is signed by a key of kind `phone`, `phone-direct`, `desktop` or `web`; a `webhook` key is refused. It has no end of its own, but
one dated ahead of the gateway's clock is refused: its revision would refuse every later statement. Its signature can be checked only
while the device's certificate is known, so the orchestrator sends it to the internal API at once.

## Refusals

| Status | `error_code` | When |
| --- | --- | --- |
| 402 | `project_limit_reached` | The month's limit of the project is reached |
| 402 | `project_person_limit_reached` | The month's limit of this person in the project is reached |
| 402 | `project_owner_exhausted` | The owner's own balance or debt limit |
| 402 | `project_pledge_required` | No statement, an ended one, or one the owner did not sign |
| 403 | `project_refused` | The header does not read, the call is not signed, the person or the chat is not of the project, a socket, or projects are off |
| 429 | `project_too_many_in_flight` | The project runs `projects.maxInFlight` calls, all its members together |
| 503 | `project_unavailable` | The orchestrator did not answer |
| 503 | `budget_unavailable` | The ledger did not answer, or holds a newer statement than the orchestrator |

**What can pass a limit.** A limit counts what the ledger has booked. A call is debited when it ends, and its slot is free once the
debit is queued. So a project can pass its limit by the calls in flight, and by what waits in the debit queue, the outbox or the
ledger's own queue: watch their age. A debit the ledger refuses, such as a model with no price in the project's currency, costs
nothing and counts for nothing: price every model in every currency a project may have.

**After a hand-over** the former owner still pays for the calls that had started. Until the next owner signs, the ledger holds the
former owner's terms, and only the orchestrator's word says that they no longer apply. A monthly limit of zero, signed by the former
owner, ends that too.

**One member can fill the project's slots** when `budget.maxInFlight` is as high as `projects.maxInFlight`. Keep the second higher.

## What changes for a project call

- **The usage record** names the owner as `account_id`, with `project_id`, `member_id` and `currency`. It has no thread and no message
  id: the owner learns how much each person spent, never in which chat.
- **What the gateway keeps** (stored responses, background runs, the routing key) belongs to the person *in that project*. It is not
  found from the person's own chats, and the account purge removes it.
- **A person's own model keys** are not listed or used: a model `own.…` is an unknown name.
- **WebSockets** (the Responses mode and live dictation) are refused: membership is checked per request, and a socket stays open.
- **The reconciler** sends a lost debit again with the same owner, member and project. It skips a record that lost one of the three.

## The internal API

On its own port (`projects.internal.port`, default 3012), for the orchestrator's workload signature alone. CBOR both ways; a failure is
`{class, message}`, as for the [own keys](own-keys.md#the-internal-api).

| Route | Body | Answers |
| --- | --- | --- |
| `PUT /internal/projects/{project}/pledge` | `{statement, ownerSubject}` | `204`, `400 bad_request`, `422 pledge_refused`, `409 stale_revision`, `503 ledger_unavailable` |
| `GET /internal/projects/{project}/usage?ownerSubject=&currency=&month=YYYY-MM` | none | `200 {people: [{subject, amountMicros}]}`, `400 bad_request`, `503 ledger_unavailable` |

## Settings

See `projects` in `config.example.yaml`. It needs `identity.signedAgents`, `budget.mode: enforce` with `budget.treasury` and its
`debit`, and `limits`. adam-treasury must have the budget procedures (`setBudget`, `getBudgetAllowed`, `getBudgetUsage`).

Switch it on in this order. An older version of any of them drops the project from a debit and says nothing, so the owner would be
debited past the limits.

1. Update every replica of adam-treasury, and list `projects.ledgerSubject` in its `auth.budget_subjects`.
2. Update every replica of the gateway **and the reconcile job**.
3. Add the `projects` section.

To go back to an older version: remove the section first, then wait until the outbox is empty.
