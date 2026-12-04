# Fleet egress through WireGuard tunnels

A node can send its fleets' internet traffic out through a pool of WireGuard client tunnels
instead of its own address. Each fleet brings up its own random selection of the pool and each
VM leaves by one of them. A guest's packets are never routed to the internet: on a tunnel node
the fleet's egress proxy is the only way out. Off by default.
Code: `crates/network/src/wireguard.rs` (tunnels, the fleet table, probe, failover choice),
`crates/network/src/native_proxy.rs` (proxy, transparent relay, resolver),
`crates/driver/src/host.rs` (`wireguard_repair`, on each observation). Tests:
`crates/network/tests/test_wireguard.rs`, `crates/driver/tests/test_wireguard_observe.rs`.

## The path

    VM ── tap ──> fleet table mpw_<uid7> ──> the fleet's egress proxy (on 10.S.0.1) ──> socket bound to
                  (DNAT; anything else:       explicit proxy / relay / resolver          the VM's tunnel
                   rejected, counted)                                                     mpwg<uid7><ii> ──> its UDP leaves by
                                                                                                             the default route or
                                                                                                             network.wireguard_route_table

- **DNS.** Every guest UDP 53 packet, to any address, is DNATed to the proxy's resolver
  (`proxy port + 512`). The resolver forwards the query unchanged through the VM's tunnel to the
  tunnel config's `DNS` server (1.1.1.1 when the config names none). Any record type works.
  Guests keep their resolv.conf (public resolvers); the redirect makes those queries go through
  the node's resolver. A proxy-mode VM gets `REFUSED`, because it keeps its allowlist. With no
  healthy tunnel the answer is `SERVFAIL`.
- **TCP, any port.** A plain `internet` VM's TCP to anything outside its fleet's /16 is DNATed to
  the proxy's transparent relay (`proxy port + 256`). The relay connects to the original
  destination (SO_ORIGINAL_DST) from a socket bound to the VM's tunnel, and only to public
  addresses. TLS is relayed as it is, not intercepted, so the VM needs no CA. The host name is
  read for the log from the TLS SNI or the HTTP Host header.
- **Proxy-mode VMs** (`capture: requests | content`) use the proxy explicitly, as on any node: allowlist,
  request log and content capture. Their upstream sockets are bound to their tunnel.
- **Not supported on a tunnel node:** UDP other than DNS (QUIC and HTTP/3 fall back to TCP),
  ICMP, and IPv6. These fail closed and visibly: the fleet table rejects them with ICMP
  "administratively prohibited" and counts them (`nft list chain ip mpw_<uid7> closed`).
- **Logged:** every DNS query, relayed connection and proxied request goes to the fleet's
  `network/egress/connections.jsonl` (and `requests.jsonl`). Each record carries `exit` (the
  tunnel's config name) and bytes.
- The fleet's iptables chains add no forward accept and no MASQUERADE for a tunnel fleet's VMs,
  so the final `DROP` is a second fail-closed layer. Image-build VMs are fleets too.

## Kernel state, named by the fleet only

- **Per fleet:** links `mpwg<uid7><ii>` (an address and `up`, nothing else), and the nftables
  table `mpw_<uid7>`. There is no route, rule, table or mark per tunnel. A socket bound to a
  device (SO_BINDTODEVICE) is routed out of that device without any rule. Address slots are
  reused by later fleets, so nothing is keyed by slot. Two fleets that use the same slot one
  after the other never touch each other's state. The old per-tunnel rules
  (`fwmark/oif … lookup 0x6d00SSII`) were keyed by slot. A teardown or a stale pass of a former
  fleet deleted the rules of the new fleet in its slot and left its links up.
- **Per node, only with `network.wireguard_route_table`:** each link marks its own encrypted
  packets (`FwMark 0x6d000001`). Two rules handle them:
  `ip rule 5100: fwmark 0x6d000001 lookup <table>` and `5101: fwmark 0x6d000001 unreachable`.
  If the table loses its default route, those packets are dropped, never sent by the main table.
  A start is refused when the table has no default route.
- **Start:** first the fleet table (fail closed), then a check that the table is present, then
  the links. A bring-up whose fleet table is gone is refused, so no link outlives its fleet.
- **The record:** the fleet's network section (`<controlRoot>/fleet-control/NAME/fleet.json`,
  `network`: slot, `lease`, addresses, tunnels, report, `layout`, `installed`) names each link
  before it is created and forgets it after it is deleted (`network::record`).
- **Teardown (stop or delete):** exactly what `installed` names: the fleet's tables under the
  link lock, then its links, one request each, all at once (and an earlier version's rule
  tables its section names); then the section is released. A released section names nothing,
  so a repeated stop does nothing.
- **Service start:** each earlier record (`runtime/network.json`) becomes a section once; then
  links, tunnel tables and earlier-version rules that no section names are removed.

## Tunnels per fleet, bounded

- `network.wireguard_per_fleet` links are brought up in one batch (`wg setconf` 8 per thread),
  chosen uniformly at random from configs whose server no other link on the node uses. One
  key on two links to one server would make the server see one peer jumping between addresses.
- Those without a handshake within `network.wireguard_handshake_s` are deleted. **One**
  replacement round follows, of at most a quarter of the request (1 to 16;
  `network.wireguard_start_spare_fraction`, `network.wireguard_start_spare_max`).
- Node-wide, at most `network.wireguard_handshakes_per_min` links are brought up per 60 s,
  across starts and replacements. Starts, including recover and reconcile, wait for
  room for their first round, capped at the minute ceiling. At the deadline setup proceeds.
  Each link batch charges only the links it selects against the allowance available then.
  With no queue for waiting starts, those that find room at the same time share the allowance
  in link-lock order at bring-up, so a start may get fewer tunnels or the “retry in a minute” refusal.
  The spare round and running repairs take their allowance immediately. The report gives
  seconds waited (`waited_s`) and links skipped at the ceiling (`throttled`).
- A fleet starts with any healthy tunnel. Its `network.wireguard` event says
  `requested`/`healthy`/`attempts`/`dead`. With none healthy, the start is refused with the
  reason. VMs spread evenly over the healthy tunnels (VM `i` takes tunnel `i mod healthy`), and
  a resumed VM keeps its tunnel while that tunnel is healthy.
- **While running:** if a lookup or connect through a tunnel fails within
  `network.wireguard_connect_s`, the proxy (relay and resolver too) moves that VM to another
  healthy tunnel at once and retries there once. Each observation (about every 5 s) probes
  every tunnel. Dead tunnels (no answer, or no handshake for `network.wireguard_stale_s`, 180 s) are
  replaced, at most 4 per pass and at most once per 60 s (`network.wireguard_replace_max`,
  `network.wireguard_replace_interval_s`). When
  most tunnels fail at once, the pass holds and replaces nothing. A fleet set up by an earlier
  version (`layout` 1 in its section) is left exactly as it is until its own stop.

## Configuration (node config store, `multiplet config set KEY VALUE`)

| Key | Default | Effect |
| --- | --- | --- |
| `network.wireguard_dir` | null (off) | Directory of client configs (`*.conf`, wg-quick format; `PrivateKey`, IPv4 `Address`, optional `DNS`; one `[Peer]` with `PublicKey`, `Endpoint`, `AllowedIPs`). Other wg-quick settings are ignored. Keys go to `wg setconf` on stdin only and are never logged. |
| `network.wireguard_per_fleet` | 16 (1..=250) | Tunnels per fleet, never more than the fleet's internet VMs. |
| `network.wireguard_handshake_s` | 5 s | How long a start waits for handshakes, per round. |
| `network.wireguard_connect_s` | 2 s | Connect/lookup timeout through a tunnel before failover; also the probe timeout. |
| `network.wireguard_route_table` | null | Routing table (a number) for the tunnels' own UDP; null means the default route. |
| `network.wireguard_handshakes_per_min` | 40 | Node-wide link bring-ups per 60 s, to protect the shared provider key. |
| `network.wireguard_allowance_wait_s` | 90 s | Maximum allowance wait before the first round. Zero skips the wait and its lock. |

The start's spare round, the replacement bounds, the stale bound and the handshake poll are keys
of the same section (`docs/config-reference.md`).

Each node uses its own conf set, and a key is never used on two nodes. On a node with a second
uplink, give that uplink a table with its default route and a `from <its address>` rule (or
loose `rp_filter`) so that replies are accepted, then set `network.wireguard_route_table` to
that table.

## Measured (private network namespace, local provider, throwaway keys, on a busy node)

- Bring-up: 16 tunnels in 0.3 s (whole network setup 0.7 s); 128 tunnels in 0.4 s, all 128
  carrying traffic from distinct addresses.
- Teardown: 16 links in 0.8-1.6 s; 128 links in 4.9-5.3 s. That is the kernel's per-link
  WireGuard destruction. One request per link at once is the fastest way measured: one netdev
  group took 11 s and one batch 19 s.
- Failover: a VM's next request succeeds by another tunnel 2.1 s after its server is blocked,
  and the next pass replaces the tunnel. A healthy pass adds no kernel state.

## Verifying on a node

`wg show interfaces` lists `mpwg<uid7>..` links. The fleet's `network.wireguard` event shows
`healthy`. From a VM: `getent hosts api.ipify.org`, `curl https://api.ipify.org` returns a tunnel
address, never the node's, and the request appears in `connections.jsonl` with `exit`.
`ping 1.1.1.1` fails ("Packet filtered"). After the stop, nothing named `mpwg<uid7>`/`mpw_<uid7>`
remains. Local tests, as root, run in private namespaces and never touch the machine's own:
`sudo <test_wireguard binary> --ignored --test-threads 1 --nocapture local_`.
