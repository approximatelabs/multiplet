# Security

## Reporting a problem

Please report a security problem privately, by email to **contact@multiplet.ai**, and not in a public
issue. Say what you found, how to reproduce it, and which version or commit you tested. We will
confirm we received it, tell you what we find, and credit you in the fix unless you prefer otherwise.

Please give us a reasonable time to fix a problem before you publish it.

## What Multiplet isolates

Multiplet runs code that AI agents write. Each agent group's VMs are Firecracker microVMs under a
jailer; a fleet's network policy, storage quotas and secrets are enforced on the node, outside the VM.
Reports we most want to hear about:

- a guest reaching the host, another fleet, or another organization's data;
- a fleet escaping its network policy or its storage quota;
- a secret, key or internal address appearing in a run archive, an API answer or an agent's view;
- one organization reading or changing another's fleets, datasets, models or secrets through the
  control-plane API.

## Supported versions

Fixes go to `main`. There are no maintained release branches yet.
