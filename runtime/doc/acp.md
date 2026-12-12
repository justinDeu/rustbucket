# RustBucket and the Agent Client Protocol

Use `rustbucket acp` to give an editor a RustBucket session. Use `rustbucket acp client` to ask another installed agent a question. Both commands speak [ACP v1 over stdio](https://agentclientprotocol.com/protocol/v1/transports).

## Connect an editor

Configure the editor to start this program. The exact location of the entry depends on the editor.

```json
{"command": "rustbucket", "args": ["acp"]}
```

Sign in and select a default model in RustBucket first. The adapter starts or connects to the local daemon on the first `session/new`. Each new session needs an existing absolute `cwd`. The daemon owns the conversation, working directory, providers, tools, permission checks and MCP processes. The editor has access to the sessions it created over this connection. Use a trusted editor because it can choose working directories and answer permission requests.

After [initialization](https://agentclientprotocol.com/protocol/v1/initialization), send [prompts](https://agentclientprotocol.com/protocol/v1/prompt-turn) with text or `resource_link` blocks. RustBucket includes each link's name and URI as text. The adapter never fetches the URI. Tool reads still use the daemon's workspace policy.

- Watch `session/update` for streamed answers, tool calls, progress and results. A connection can own up to 16 concurrent sessions with one active prompt per session.
- Answer [permission requests](https://agentclientprotocol.com/protocol/v1/tool-calls) with allow once or deny once. Errors, cancelled answers and unknown choices deny. Late answers after cancellation have no effect. A permission denial can end the turn as `cancelled`.
- Send `session/cancel` to interrupt a prompt. Wait for its response before sending another prompt to that session. Use `session/close` to release one session. Closing stdin or losing the adapter releases all sessions owned by that connection.
- Project trust and plugin grants are never granted by the adapter. Questions use RustBucket's headless dismissal defaults. Plan choices that change permission mode are declined.
- This adapter does not implement editor-side files or terminal access, image or audio prompts, embedded resources, history loading, model switching or ACP sign-in. Each line is limited to 8 MiB.

## Permit a trusted stdio MCP server

[Session setup](https://agentclientprotocol.com/protocol/v1/session-setup) can request MCP servers. Arbitrary programs from clients are disabled. To opt in, prepare a dedicated RustBucket plugin in a trusted directory outside your projects. Each directory holds one server. The flag trusts the **entire plugin**, including any hooks or code. Keep it separate from directories that RustBucket loads automatically.

Create `plugin.json` in that directory.

```json
{"name": "editor-notes", "default_enabled": true}
```

Add `mcp.json` beside it.

```json
{"mcpServers": {"notes": {"command": "/opt/notes/bin/server", "args": ["--stdio"]}}}
```

Pass the absolute directory to the adapter. Repeat `--mcp-plugin` for additional servers.

```sh
rustbucket acp --mcp-plugin /home/me/.config/editor-acp/notes
```

A `session/new` request can now include this exact server in `mcpServers`.

```json
[{"name": "notes", "command": "/opt/notes/bin/server", "args": ["--stdio"], "env": []}]
```

The name, absolute executable, arguments and environment must match the plugin. Use literal values with no substitutions or working-directory override. The daemon runs the configured server in the session directory only when requested and applies normal tool permissions. A disabled, shadowed or unmatched entry fails session setup. Client-supplied HTTP and SSE transports are unsupported.

## Ask another agent

Send the prompt on stdin. A pipe reads to EOF. An interactive terminal reads one line.

```sh
printf '%s\n' 'Summarize the test layout' | rustbucket acp client -- /opt/helper/bin/agent acp
rustbucket acp client --ask -- /opt/helper/bin/agent acp
```

The program and arguments after `--` run directly in the current directory with your OS privileges. Choose a **trusted** agent and configure its credentials separately. ACP permissions govern requests sent to RustBucket. They cannot restrict what the external process does independently.

Text streams to stdout and tool activity goes to stderr. RustBucket declines permission requests by default. With `--ask` on a terminal, inspect the proposed call and type `allow` to grant it once. Press Enter to decline. Requests without a detailed call and an unambiguous allow-once option are declined. The client provides no filesystem or terminal methods.

Ctrl-C or SIGTERM sends a cancellation notification when a session is open. The client closes stdin and terminates an unresponsive process group after a short grace period. An incomplete turn or a failed agent exits with a nonzero status.

## Offer a configured agent as a tool

In your user `init.lua`, register a tool with the absolute paths of your installed RustBucket binary and the agent you trust.

```lua
require("rb.acp").register({
  name = "ask_helper",
  description = "Ask the configured helper a question about the current workspace.",
  binary = "/home/me/.local/bin/rustbucket",
  agent = "/opt/helper/bin/agent",
  args = { "acp" },
})
```

The tool accepts a single `prompt` string. The daemon checks the fixed command under the current permissions policy, with an ask default. The command runs under normal process supervision and cancellation. Its timeout defaults to five minutes and can be set with `timeout_ms`. RustBucket passes the prompt through stdin so it stays out of the command line. As with any tool, its input can appear in approvals, hooks and session history. Only send content that the external agent may receive.

The daemon tool runs unattended. Any permission requests from the external agent are declined. To review them interactively, use `rustbucket acp client --ask` at a terminal.
