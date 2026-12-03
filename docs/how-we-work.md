# How we work

This is the method every implementer and reviewer follows. Its purpose is that an implementer and
a reviewer can never be working from two different answers.

**Three places, three questions.**

| Question | The one place that answers it |
|---|---|
| What is the system, and how does it fit together? | This repository's README and `crates/*/README.md`, and the architecture description in the maintainers' `skyengpro/another-context` repository (private) |
| Why is it like this, and since when? | The decision records: `adr/adam-gateway/` (cited in code as `ADR-AG-NNNN`) and the `another-backend` decisions that still govern the gateway (cited as `ADR-NNNN`), both in `skyengpro/another-context` (private) |
| Who is doing what, and is it done? | The maintainers' board |

Tickets, pull request descriptions, chat threads and code comments are **not** sources of truth.
They point at one of the three. A ticket that disagrees with an accepted ADR is out of date: fix
the ticket.

**Rules for a pull request.**

1. **It links its ticket** on the board.
2. **It doesn't contradict an accepted ADR.** If the change needs a different decision, the same
   pull request adds a new ADR that supersedes the old one, and the reviewer approves the decision
   along with the code. Decisions are never changed in a ticket, a comment or a chat.
3. **It updates the architecture description** when it changes something described there (a
   surface, a flow, a rule, a deployment step). A reviewer who sees behaviour the description
   doesn't match asks for the update before approving.
4. **Reviewers cite, they don't remember.** A review comment that says "this is wrong" points at
   the section or ADR it relies on. If no section or ADR covers it, the question goes into a new
   ADR, not into the review thread.
5. **Code comments cite ADRs by number** (`ADR-AG-0001` for this repository's own, `ADR-0058` for
   the `another-backend` ones), never "design decision N" from a document that isn't in a
   repository.
6. **Commits follow Conventional Commits**; release-please turns them into versions and changelogs.
7. **Wire and operational values do not change in a move or a refactor**: HTTP paths, header names,
   media types, CBOR layouts, config keys, metric, span and attribute names, error codes, Redis key
   formats, test vectors and golden files. They are contracts with the callers and the dashboards.

**When the description and the code disagree**, the accepted ADRs decide which one is wrong. If no
ADR covers it, raise it on the pull request and write one.

**AI agents** read the same documents. `AGENTS.md` points here, so an agent implementing a ticket
and an agent reviewing it start from the same answers.

**Language.** Plain words. A term is explained the first time it appears.

## Related

- Before you push, run `just check`: it runs what CI runs.
