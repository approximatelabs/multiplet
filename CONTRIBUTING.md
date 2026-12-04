# Contributing to Multiplet

Thanks for wanting to improve Multiplet. This page says how to send a change and what you agree to
when you do.

## Before you start

- For anything larger than a small fix, open an issue first and say what you want to change and why.
  It saves you writing something that does not fit.
- Read [ARCHITECTURE.md](ARCHITECTURE.md). The fleet file is defined once in the
  `spec` crate, only the control plane calls the node API, and deployment settings live in
  each node's local configuration. Acceptance checks are under `checks/stories/`.

## Making a change

- Keep a change to one thing. Say in the commit message what changed and why.
- Add or update tests with the change. Run the suites for what you touched (commands in the
  [README](README.md)); a change is merged only when every suite passes.
- Behaviour the specifications describe (`node/api/SPEC.md`, `spec/DATASETS.md`)
  changes together with them.
- The agent runtime, Affordance, is a separate project pinned by commit and used unmodified. Changes
  to the runtime go to Affordance, not here.

## Licence of contributions

Multiplet is source-available under the [Multiplet Source License](LICENSE). By submitting a
contribution you agree to clause 6 of that licence: you keep your copyright, and you grant
Approximate Labs Inc. a perpetual, worldwide, non-exclusive, royalty-free, irrevocable licence to use,
copy, modify, distribute and sublicense your contribution under any terms, including the Multiplet
Source License and commercial terms. This is what lets the project be offered under one licence to
everyone, and later under more permissive terms.

Sign off each commit to confirm you have the right to contribute it (the
[Developer Certificate of Origin](https://developercertificate.org/)):

```
git commit -s
```

That adds a `Signed-off-by: Your Name <you@example.com>` line. If your employer owns what you write,
make sure they allow the contribution.

## What we cannot take

- Code copied from a project whose licence does not allow relicensing it under these terms (GPL and
  AGPL code, for example).
- Changes that name one deployment (host names, addresses, home directories) or that add a second
  way to do something the code already does.
