# loregraph behind MCPdef

[MCPdef](https://github.com/lucheeseng827/mcpdef) is an MCP gateway. Put it
between your agents and `lore mcp`, and it:

- passes on only the memory tools you list, and tells the agent when it refuses
  one;
- keeps a hash-chained record of every call: who asked, for which tool, and what
  was decided. `mcpdef audit verify` finds a record changed, or one removed from
  among the others. Records cut off the end leave a shorter chain that still
  verifies: to catch that, keep the head and count it prints somewhere else, and
  verify against them (`--head`, `--count`).

loregraph serves the same graph, with the same answers, as it does without
MCPdef. Two setups are here: one for your own machine, and one for a team.

## On your own machine: `mcpdef.toml`

Your agent talks to MCPdef over stdio, and MCPdef starts `lore mcp` itself.
With `lore` and `mcpdef` installed (see MCPdef's README), copy
[`mcpdef.toml`](./mcpdef.toml) into your project, beside `.lore`, and register
MCPdef where you registered `lore mcp`:

```bash
claude mcp add loregraph -- mcpdef run --config mcpdef.toml
```

It allows all six memory tools. Take `memory.note` off its list for an agent
that should only recall. The record goes to `.mcpdef/audit.log` in the project:

```bash
mcpdef audit tail --path .mcpdef/audit.log
mcpdef audit verify --path .mcpdef/audit.log
```

## One memory for a team's agents: `compose.yaml`

MCPdef serves Streamable HTTP and runs `lore mcp --read-only` on a graph that is
mounted read-only. The recall tools pass and `memory.note` is refused. The graph
is kept by its one writer where the transcripts are, `lore watch` on the host,
and the server here takes up what it writes. This follows the README's "Running
several agents against one memory".

loregraph speaks MCP over stdio, so its `lore` binary has to be inside MCPdef's
image: the [`Dockerfile`](./Dockerfile) copies it in from loregraph's.

Copy `compose.yaml`, `Dockerfile` and `mcpdef.compose.toml` into your project,
and run these from there:

```bash
lore index --sessions ~/.claude/projects --repo . --data-dir ./lore-data
docker compose up -d --build        # or LORE_DATA=$PWD/.lore: a graph you already keep
claude mcp add --transport http loregraph http://127.0.0.1:7878/mcp
```

This is what an agent gets, against the graph of loregraph's example sessions:

```console
$ curl -s http://127.0.0.1:7878/mcp -H 'content-type: application/json' \
    -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory.recall_decision","arguments":{"topic":"durable store"}}}' \
  | python3 -c 'import json,sys; print(json.loads(json.load(sys.stdin)["result"]["content"][0]["text"])[0]["decision"])'
Let's use redb for the durable store instead of sled — it has clean crash-safe transactions and stays pure-Rust for a clean static musl build.

$ curl -s http://127.0.0.1:7878/mcp -H 'content-type: application/json' \
    -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory.note","arguments":{"text":"retries back off exponentially"}}}'
{"jsonrpc":"2.0","id":2,"result":{"content":[{"text":"MCPdef denied: tool 'memory.note' is not on the allowlist for 'loregraph'","type":"text"}],"isError":true}}

$ docker compose exec mcpdef mcpdef audit tail --path /var/lib/mcpdef/audit.log
{"seq":0,"ts_unix_ms":1792315274115,"agent":"agent:unknown","server":"loregraph","method":"tools/call","tool":"memory.recall_decision","decision":"allow","latency_ms":2,"peer":"172.18.0.1:42860","prev_hash":"0000000000000000000000000000000000000000000000000000000000000000","hash":"506ade350a3682a74ebbb7b5c2c946a02a153e88d5f1285864124e28fb65ebb9"}
{"seq":1,"ts_unix_ms":1792315274140,"agent":"agent:unknown","server":"loregraph","method":"tools/call","tool":"memory.note","decision":"deny","rule":"not-on-allowlist","latency_ms":0,"peer":"172.18.0.1:42870","prev_hash":"506ade350a3682a74ebbb7b5c2c946a02a153e88d5f1285864124e28fb65ebb9","hash":"6a5a92cccdac0b8d2806c8189d1aa052d99f827ff90cc8dc1995addf8ba7eb3b"}

$ docker compose exec mcpdef mcpdef audit verify --path /var/lib/mcpdef/audit.log
chain OK · 2 record(s) · head=6a5a92cccdac0b8d2806c8189d1aa052d99f827ff90cc8dc1995addf8ba7eb3b
```

The port is published on this machine's loopback alone. MCPdef warns at start
that it listens on every interface of its container, with neither TLS nor auth
on. To serve other machines, give it both first: `[gateway.tls]` and
`[gateway.auth]` in MCPdef's docs/CONFIG.md.

## Check both

```bash
bash examples/mcpdef/check.sh
```

This builds a graph from loregraph's example sessions and runs both setups on
it. It checks the tools each lists, that a recall answers, that a note is
refused over HTTP and taken over stdio, and that each ledger verifies. It needs
Docker with Compose, git, curl and python3, and port 7878 free.
