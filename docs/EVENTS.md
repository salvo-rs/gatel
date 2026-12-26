# Events

Every structured event Gatel emits, by target. `cargo run -p xtask` fails if
this list and the code disagree in either direction — an event that stopped
being emitted, or one added without being written down. A name here is part of
the interface: something is alerting on it.

Access logs are not here. They are one line per request, in their own format, to
their own destination — see `access-log` in `README.md`.

## `gatel::process`

| Event | When |
|---|---|
| `process_started` | The binary started and is about to read its configuration. |
| `shutdown_started` | A signal arrived. In-flight requests are being finished. |
| `shutdown_complete` | Everything drained, or the grace period ran out. |

## `gatel::admin`

| Event | When |
|---|---|
| `admin_serving` | Explicit CLI opt-in starts the loopback management listener (memory-only or checkpoint mode); includes its actual address, never the token. |

## `gatel::config`

The configuration transaction. Exactly one of the first four follows every
attempt.

| Event | When |
|---|---|
| `config_committed` | A generation was published. Carries the generation, `spec_hash` and `plan_hash`. |
| `checkpoint_bootstrap` | Warns that startup uses a read-only checkpoint; subsequent reloads are not persisted. No configuration body or checkpoint path. |
| `checkpoint_mode` | Explicit checkpoint-only run mode starts; the checkpoint precedes publication and a crash can leave a saved update without a receipt. |
| `checkpoint_reload_failed` | The watcher retains the live configuration and retries on the next observation after a pre-replacement storage failure. An indeterminate save stops the watcher for reconciliation. |
| `config_rejected` | The configuration is invalid. The previous generation still serves. |
| `prepare_failed` | Valid but unbuildable — a port in use, a certificate that will not load. No generation was consumed. |
| `candidate_stale` | A source moved while this candidate compiled. Something newer will report for itself. |
| `watch_updated` | A directory subscription was added or removed successfully (`directory`, `add`). |
| `watch_update_failed` | Adding/removing a directory subscription failed (`directory`, `add`, `error`); later reconciliation retries and polling carries on. |
| `watch_unavailable` | No watcher could be started at all. Reloads depend on polling and signals. |

## `gatel::listener`

| Event | When |
|---|---|
| `serving` | The process is accepting on its first generation's addresses. |
| `listener_started` | An address began accepting. |
| `listener_stopped` | An address stopped, because a reload no longer names it. |
| `accept_failed` | One accept failed — usually file descriptors. The loop backs off and continues. |
| `socket_transfer_failed` | A dedicated HTTP worker could not register an accepted socket. The connection closes before the handshake. The listener continues accepting connections. |

## `gatel::connection`

| Event | When |
|---|---|
| `connection_closed` | A connection ended with an error worth seeing. |
| `tls_handshake_failed` | A handshake did not complete. Ordinary on a public port. |
| `proxy_header_refused` | A connection to a `proxy-protocol` listener was closed: the peer is not a trusted proxy, or its PROXY header could not be read. |
| `tls_handshake_timeout` | A client opened a connection and never finished the handshake. |
| `tunnel_closed` | An upgraded connection ended, with why: closed, idle, expired or error. |
| `upgrade_failed` | An upgrade was agreed and then could not be established. |
| `client_upgrade_unavailable` | The backend agreed to upgrade, but the client connection cannot be. |

## `gatel::request`

| Event | When |
|---|---|
| `route_timeout` | A route did not produce a response head within its `timeout`. |
| `rewrite_failed` | A `rewrite` produced something that is not a valid path. The request continues unchanged. |

## `gatel::upstream`

| Event | When |
|---|---|
| `upstream_failed` | A proxied request got no usable answer. Carries the status the client was given. |
| `checkout_failed` | A connection to a backend could not be obtained. Nothing had been sent, so another endpoint may be tried. |
| `endpoint_ejected` | Passive health took an endpoint out of rotation. |
| `retry_budget_exhausted` | A request would have been retried, and was not: too much of this upstream's live traffic is already retries. The client gets whatever the last attempt failed with. |
| `upstream_upgrade_unavailable` | The backend answered 101 without giving a connection to take over. |

## `gatel::runtime`

| Event | When |
|---|---|
| `upstream_state_resolved` | A commit resolved an upstream's state, and something was not reused. |
| `endpoint_health_changed` | A probe changed an endpoint's verdict. Only a change, never a round. |
| `probe_started` | A health check worker started for an upstream. |
| `worker_restart_scheduled` | A probe, resolver or census service exited unexpectedly; `service`, `upstream`, `panicked`, and `delay_ms` describe its bounded recovery delay. `upstream` is empty for the process-wide census. Panic payloads are not included. |
| `probe_stopped` | A worker stopped, because a reload no longer asks for it. |
| `endpoint_resolved` | A named backend now resolves to a different set of addresses. Carries the new set and how many idle connections were dropped because their address is gone. |
| `endpoint_resolve_failed` | A name could not be looked up. Only the first failure since the last success, so a name that is down does not log every round. The addresses already held are kept. |
| `resolver_started` | A worker that looks names up started for an upstream. |
| `resolver_stopped` | A worker stopped, because no backend of that upstream is named any more. |
| `state_retired` | State nothing in the new generation needs was released. |

## `gatel::certificate`

| Event | When |
|---|---|
| `certificate_loaded` | A certificate was read and installed for a site. |
| `certificate_issued` | The development authority issued one. |
| `certificate_forgotten` | A site no longer exists, so its certificate was released. |
| `internal_ca_created` | The development authority was generated, on first use. |
| `certificate_pending` | A site asked for an automatic certificate and has none yet. It cannot be served over TLS until one arrives. |
| `certificate_order_failed` | The certificate authority refused, or could not be reached. The site keeps whatever it has and the order is retried later. |
| `certificate_not_saved` | An issued certificate could not be written to disk. It is being served, but a restart would have to order it again. |
| `challenge_presented` | An answer to an ACME challenge is now being served by every listener. |
| `challenge_finished` | The authority is done with a challenge, and the answer has been withdrawn. |

## `gatel::directive`

| Event | When |
|---|---|
| `forward_auth_unreachable` | `forward-auth` could not reach the service that decides. The request was refused with 503: a check that cannot run is not a check that passed. |

## `gatel::file`

| Event | When |
|---|---|
| `read_failed` | `file-server` could not read a file it had already found. |
| `resolve_task_failed` | `file-server` failed to join its blocking path-resolution task. |

## `gatel::precompress`

Debug-only offline CLI diagnostics. No asset path or body is included.

| Event | When |
|---|---|
| `precompress_phase_started` | Entering a sequential stage: `scan`, `read`, `staging`, `encode_write`, `publish`, or `stdout`. |
| `precompress_phase_finished` | Leaving the stage scope, with `stage` and `elapsed_ms`. Also emitted on error returns; it does not assert success or durability. A killed/hung process may have only a start event. |
