# Release planning template

Copy each block into the file named above it. Replace the placeholders and
instructions, then check the relative links in both directions. See the
[release index](README.md) for directory and stage conventions.

## `<version>/PLAN.md`

```markdown
# ArchiveSift <version> — <user outcome>

| Item | Value |
| --- | --- |
| Stage | Planned |
| Base | <branch, commit, current host version> |
| Target | <proposed or confirmed host version> |
| Verification | [Test procedure and results](VERIFICATION.md) |
| Next task | <ID and first action> |

## Scope and decisions

Describe what users can do, the existing behavior that must survive, the
release boundary, and any assumptions that need a decision. Identify the
host, client, package and data format versions affected.

## Delivery order

| Done | ID | Change | Depends on | Acceptance cases |
| --- | --- | --- | --- | --- |
| [ ] | [T1](#t1) | <independently reviewable change> | Baseline | [T1](VERIFICATION.md#t1) |

## T1

### <imperative task name>

- **Current behavior.** Identify the entry point, observed limitation and reproduction.
- **Implementation.** Name the modules, functions and data flow. Distinguish
  proposed files from existing ones. Give inputs, outputs, defaults and errors.
- **Consistency.** Describe transaction boundaries, retries, cancellation,
  migration of existing data and handling of concurrent edits where applicable.
- **Verification.** Link the matching cases. Give the expected observable
  result and the rule for accepting or reverting this change.

Repeat the section for each task. Include a separate release task covering
versioning, documentation, artifacts, platform checks and rollback.

## Handoff

Record the last verified commit, next open task, remaining failures and the
next command. Update this after each independently verified change.
```

## `<version>/VERIFICATION.md`

```markdown
# ArchiveSift <version> verification

Follow the [implementation plan](PLAN.md) and record results in [Evidence](#evidence).

## Baseline

Specify the working directory,
toolchain, fixture setup, platform dependencies and cleanup. Label commands
that become available only after implementation.

## T1

| Case | Task | Fixture and initial state | Action | Expected result |
| --- | --- | --- | --- | --- |
| T1.1 | T1 | <reproducible inputs> | <command or UI steps> | <exact assertions> |

Cover normal use, old data, invalid input, interrupted work and recovery.
For performance changes define the workload, baseline, comparison method,
correctness oracle and acceptance threshold. Include manual smoke tests
for visible changes and a rollback drill for migrations.

## Evidence

| Case | Commit | Platform and toolchain | Command or run | Result | Follow-up |
| --- | --- | --- | --- | --- | --- |
| T1.1 | <SHA> | <OS and versions> | <command or link> | Pending | <next step> |

Record the actual pass, failure and skip counts. Distinguish baseline
observations from checks run against the candidate. Keep a pending case
open until there is evidence or a documented scope decision.
```
