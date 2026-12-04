# Claiming work from a shared list
Items: one file per item in /shared/queue/todo/. Use your agent id as ME.
- Claim: `mkdir /shared/queue/claims/ITEM` — success means it's yours; failure means
  someone has it, so try another. Never check first, just try.
- Keep alive: `touch /shared/queue/claims/ITEM` at least every 10 minutes while working.
- Abandoned: a claim untouched for 30 minutes may be taken over:
  `mv /shared/queue/claims/ITEM /shared/queue/stale/ITEM.$ME` (only one agent wins), then claim it.
- Done: write to /shared/queue/results/ITEM.tmp, then `mv` it to /shared/queue/results/ITEM.
