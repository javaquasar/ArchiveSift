# ArchiveSift release plans

Start with the plan for the host version you are working on. The **first open
task whose dependencies have passed** is the next unit of work. Each plan links
to its test procedure and the evidence collected for that version.

| Host version | Stage | Work | Verification |
| --- | --- | --- | --- |
| 0.3.0 (proposed) | In progress | [Search, metadata refresh and public APIs](0.3.0/PLAN.md) | [Test procedure and results](0.3.0/VERIFICATION.md) |

## Where files belong

```text
docs/releases/
  README.md                Release index and conventions
  TEMPLATE.md              Starting point for each host release
  0.3.0/
    PLAN.md                Scope, dependencies, implementation and handoff
    VERIFICATION.md        Reproduction steps, acceptance cases and results
    NOTES.md               Create when preparing the release candidate
  peerlume-integration.md  Existing feature release document
```

Use a plain host version as the directory name. A patch release gets its own
directory. Record candidate builds and commit IDs inside that version's
verification file. Extension packages and the scraper protocol have independent
versions. Keep the existing [PeerLume integration document](peerlume-integration.md)
at its stable URL.

## Starting and maintaining a release

1. Read the root [manifest](../../Cargo.toml), [contribution guide](../../CONTRIBUTING.md)
   and the latest plan. Choose a target, mark a tentative version as proposed,
   and add the newest row above older releases.
2. Copy the two sections of the [template](TEMPLATE.md) into the new version's
   `PLAN.md` and `VERIFICATION.md`. Assign stable task IDs within the release.
   Link existing source files by relative path and identify proposed files as new.
3. Move the stage through **Planned → In progress → Candidate → Released**.
   Update this index and the plan together. Keep the handoff current after each
   change. Check a task only when its required tests and evidence are recorded.
4. Record failed attempts, skipped cases and the reason for each deferral.
   Give deferred work a destination or a condition for revisiting it. If the
   code changes after verification, rerun affected checks against the new commit.
5. For a candidate, write `NOTES.md` for users with the actual behavior,
   upgrade instructions, known limitations and rollback steps. Link it here.
   Mark **Released** after recording the published version, commit, date and
   artifact location. Keep historical plans and their evidence in place.

Use synthetic examples in public documentation and tests. Put generated
benchmarks, build output and disposable libraries under ignored `target/`.
Summarize results here without local paths, private packages or user data.
