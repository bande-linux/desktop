# Agents and the MCP server

Part of [Bande Intents](../intents.md). The broker, Settings ▸ Agents, `bande-agent run`, `bande-mcp`,
`bande agent` and the skill are built. Bande contains no model and prefers no
agent: any program that speaks MCP, or that can run a command, can use the same intents.

## Intents-only

The normal way to connect an agent is **intents-only**: the broker's tools are the only tools it
has. A rule in a prompt ("use intents only") is a request and is not relied on. Three layers enforce
it:

| Layer | Enforced by | Stops |
| :--- | :--- | :--- |
| The agent program offers its model no shell, file, web or other tool | the agent program, by its launch options | a model that is misled |
| The agent sees only, all read-only, `/usr`, from `/etc` the loader cache, `alternatives`, CA certificates and a made-up `passwd`, `hosts` and `nsswitch.conf`, its program file and the folders the person was shown when adding it (never the home folder or a parent of it); a private home kept for it, writable, where the person's home is, and an empty `/tmp`; its own processes, `null`, `zero`, `random` and `urandom`, the broker's socket, a proxy to its model's host and port, and in a terminal a pseudo-terminal of its own that passes only text, cursor, colour and screen sequences, bracketed paste and, when its keys come from that terminal, the answers to where the cursor is and what the terminal is: no other socket, bus, device or terminal, no new privileges, no user namespaces | `bande-agent run` | an agent program that has other tools after all, or is compromised |
| The broker offers only permitted intents | `bande-agentd` | everything else |

There is no intent to read a password, so an intents-only agent in the sandbox has no way to ask for
one. Without the second layer that is true of the model but not of the program it runs in, which has
the person's own rights: the broker then guards against mistakes only. It cannot see what else a
client can do, so one it did not start itself counts as unsandboxed.

| Connected | Permissions | Foreign content | Asked each time | Mandates |
| :--- | :--- | :--- | :--- | :--- |
| By `bande-agent run`, sandboxed | as given | as given | `send`, `disrupt`, `critical` | yes |
| Directly to `bande-mcp` | as given, labelled "not a security boundary" | off; the person may turn it on per permission, told that strangers' text then reaches a program that can do anything they can | the same | no |
| Over SSH, or a tunnel the person runs (the person says so when adding it, and `SSH_CONNECTION` counts) | as given, the same label | never | the same, at this computer, unlocked | no |

The sandbox leaves one way out: what the agent reads goes to its model's host, under any account the
program chooses. The first connection of each run says so in a notice that names it. A model served
on this computer is the host `localhost` and its port, and nothing else is reachable; one inside the
program needs no host and gets no network.

`bande-agent run <name>` asks the broker for the run and keeps its bus connection for as long as the
agent runs. It runs the command with `/bin/sh -c` under bubblewrap (`Recommends`; the sandbox is
offered only where `bande-agent` and bubblewrap are installed), in new user, mount, process,
network, IPC, UTS and cgroup namespaces, with an empty environment but for the home, `PATH`, the user's name, language, time zone and, in a
terminal, `TERM`. The host is given by name or as `localhost`; another address is refused, since only
a name can be pointed at the proxy. The made-up `hosts` points that name at the sandbox's own
loopback, where `bande-agent` itself, the first process inside, listens on the port and passes each
connection out through a socket to the proxy outside, which connects to the host and nowhere else;
it holds the capability to listen on a low port only until it has. The private home is
`$XDG_DATA_HOME/bande/agent-homes/<token>`, named after the agent's token so that one added later
under the same name never shares it. `Remove` waits, at most ten seconds, for the agent's scopes (Connect and
Open in Terminal each start one) to end, refuses to go on while one runs, and then deletes it, a link in its place removed and not followed. Standard input and output
that are not a terminal are passed as given, so a client can talk to the program over them.

## Broker

`bande-agentd` (bus name `org.bande.Agents`) is D-Bus activated and exits when idle, no run or
connection is open and no handle lives. Per agent it keeps the permissions (as limits), the numbers
(plans, jobs, things per call, bytes and changes per hour, so undo is never flooded out), denials
and a log of intents, references, effects, outcomes and each receipt's summary, readable by the
person only and kept as long as they choose. Denials and numbers are stored before an answer, and
the log entry before Perform; where they cannot be, the call is `Unavailable`. Its end withdraws its
questions and cancels plans that wait. It holds no credentials. Each entry has the plan's token,
which the owner logs too. **Stop** ends the agent's whole systemd scope and cancels its jobs.
Settings ▸ Agents lists agents, permissions, mandates and the log, and a status item shows while one
is connected and what it does.

Its interface `org.bande.Agents` at `/org/bande/Agents` serves Settings and `bande agent`, and is
refused to a caller in a sandbox: `Agents` and `Log` (JSON), `Add`, `Remove`, `Permit` (a set, `off`,
`read` or `change`, Ask, and foreign text), `AddFolder` and `RemoveFolder` (a path, which the broker
turns into the files owner's reference itself), `Connect`, `OpenInTerminal`, `Stop`, and the signal
`Changed`. `Run(name)` is for `bande-agent` only: it makes the socket of one run and gives it with
the command, the host, the folders' paths and the agent's private home, which `Remove` deletes; when that caller leaves the bus or the agent is
stopped, the run ends and the caller's scope is stopped if it is an agent's own (`bande-agent-…`,
which `bande-agent` makes). Stop This Agent in the prompt, and a third
question that is not allowed, stop the agent until the person connects it again.

## Permissions

A domain without a set is not offered to agents; a test checks that every domain is here once. Each
set has an Ask switch for its effects that are asked each time. A set is given once: its folders,
accounts or calendars are one list and share its level and Ask.

| Set | Domains | Read gives | Change adds |
| :--- | :--- | :--- | :--- |
| Files in… (a folder) | `files`, `archives`, `documents`, `spreadsheets`, `presentations` | names and content | making, moving, changing, Trash |
| Photos; Places apart | `photos` | pictures and dates; where they were taken | copies, albums, favourites |
| Notes | `notes` | notes | making and changing |
| Calendar | `calendar` | events | events without guests |
| Tasks | `tasks` | lists | making and changing |
| Contacts | `contacts` | people | (asks) |
| Mail | `mail` | messages, text from strangers included, or *Drafts Only*, without them | filing, flags, drafts; the person sends |
| Settings | `settings` | settings | changing those that are safe |
| Apps and Windows | `apps`, `windows`, `desktop`, `terminal`, `browser` | what is open and in front | arranging windows, opening |
| Music and Video | `media`, `music`, `recordings` | players and libraries | playing, playlists |
| Clock | `clock` | alarms and timers | making and changing |
| This Computer | `session`, `network`, `devices`, `print`, `scanners`, `disks`, `processes`, `software`, `backups`, `machines`, `containers`, `accounts` | state and names | staying awake, default printer |
| Notices | `notifications`, `clipboard` | notices of what it may read | its own notices, rules, one line on the clipboard |
| Knowledge | `calculator`, `dictionary` | results | opening |
| Screen and Sound | `screen`, `sharing`, `camera`, `speech` | status | (asks) |
| Routines | `routines` | routines | (asks) |

`users` and `reports` are not offered. Apps can be excluded from agents, search and recent files in
one list.

An agent may change or trash only drafts it made and the person has not edited since. For an agent,
every `contacts` intent that writes is `disrupt`.

The person adds an agent by a name; permissions belong to it. `bande-agent run <name>` starts the
command registered under it in the sandbox with one Unix socket made for that run, so the connection
is the identity and nothing depends on a process name, path or app id. A direct connection
(`bande-mcp --agent <name>`) is a claim by a program of the same user and shares no permission with
a sandboxed agent. For a direct connection a run is everything under that name until it has been
idle for an hour. There is no token on disk and no TCP port.

## The MCP server

`bande-mcp` is a stateless adapter between an agent's standard input and output and the broker's
socket. It has no authority, no state and no network. It speaks the current stateless protocol
(2026-07-28), in which every request stands alone and carries `_meta` with the protocol version and
what the client can do, and it answers clients that still initialise (2025-11-25, 2025-06-18).
`server/discover` tells the protocol versions it speaks and what it can do: the tools, and the
tasks extension (`io.modelcontextprotocol.tasks`) for a client that says it has it, so a client can
follow a call without spending a model call on `job`. It finds the socket
from the user id, not from the environment, because clients pass almost none of it. Outside the
sandbox it first has the bus at `/run/user/<uid>/bus` start `org.bande.Agents`, which listens before
it takes its name. A client may start it once, or once per call: jobs, cursors and sets belong to
the registered agent or its sandboxed run, live in the broker and are named by unguessable handles.
Time, zone and language come from the session.

### Tools

| Tool | Does | Read only | Destructive | Open world |
| :--- | :--- | :--- | :--- | :--- |
| `find` | Find things of a type, or in every permitted domain | yes | no | if foreign content is permitted |
| `get` | Properties and content of references | yes | no | as `find` |
| `intents` | What fits words, a domain or an id | yes | no | no |
| `run` | One intent whose plan is only `read`, `read_foreign`, `show` and `change` | no | no | no |
| `ask` | One intent, or the undo of a receipt, that may need the person; opens the prompt on the screen when it does | no | yes | yes |
| `job` | Wait, at most 15 seconds | yes | no | no |
| `undo` | Undo a receipt; cancel a job whose stop loses nothing | no | no | no |

`run` refuses a plan with `send`, `disrupt` or `critical` without doing anything, as does `undo`
when the undo has one; the answer holds the same call for `ask`. The hints are therefore true for
every call, a client can let reads and `run` through, and the only prompt that matters is Bande's: a
person whose client asks for `ask` too may allow it there. Nothing is approved or asked by
elicitation, which a client may answer by itself.

### Direct tools

Two-step discovery (`intents`, then `run`) suits large models and loses small ones, and a long tool
list overflows them. So the most useful intents are also tools of their own:

- A direct tool is generated from its intent and goes through the same checks. Its name is the id
  with `_` for `.`, at most 40 of `[a-z0-9_]`; its hints come from the intent's effects. One that
  can change something also takes `again`; one that can need the person says so and works like
  `ask`.
- They are the intents of the permitted domains that are not a find or a get, one from each domain
  in turn, the domains in the broker's order and each one's intents in the order of the
  [verbs](../intents.md#verbs), at most 12 and at most 3,500 tokens for the whole list (bytes
  divided by four). A manifest says neither an intent's priority nor its place on its page. The list depends on the agent and its permissions only, has one fixed order with
  the generic tools first, and changes only when those do. Any permitted intent's tool name is
  accepted, listed or not. Anything finer waits for the evaluation set.

Their parameters: `find` {type, text, within, filters, count, cursor}; `get` {references,
properties, intent, arguments, pictures}; `intents` {words, domain, id}; `run` and `ask` {intent,
arguments, again}, `ask` also {receipt}; `job` {job}; `undo` {receipt, job}. The socket carries one
JSON object a line, `{id, tool, arguments}` — with `progress` when the client gave a progress
token — and `{id, answer}` or `{id, error}`; while an answer is waited for the broker sends
`{id, progress: {done, total}}` lines, and a `{"stop": id}` line ends the request's job. A second
request with the same id, before the first is answered, is refused. In the sandbox it
is mounted at `/run/bande-agent`, outside it is `/run/user/<uid>/bande/agents` and the first line
names the agent, `{"agent": "<name>"}`, with `"remote": true` over SSH or a tunnel; the answer is
the same object, or an error and the end of the connection. `intents` without arguments gives the
permitted domains with their intents and the permitted folders as references.

### Parameters and answers

Parameters are flat objects without additional properties: strings, numbers, booleans, arrays of
strings, closed words as enums of at most 30; no combinators, `$ref` or defaults. Nothing is
required that can be inferred, and `null` is absence. Dates accept RFC 3339, a local date or time,
and `today` and `tomorrow`. Only `find` (`filters`), `get`, `run` and `ask` (`arguments`) have an
open object, and take it as a JSON string too. Descriptions say when to use the tool, when not, and
give one example, the important words first.

An answer is one block of compact JSON text, the same object again as structured content, and an
output schema on each generic tool that says what its answers hold: `now`,
`zone`, `language`, then the result. It is at most 16,000 characters; content is cut at a boundary
with `more` and where to continue. Foreign text is in `foreign` with its source, never in an error
or a description. A picture is image content of at most 1,024 pixels, only when `get` asks for it,
and always with text. `find` names, once per type, up to five permitted intents that act on it.
`intents` returns at most five, best first, each with its parameters and a `call` ready to send;
matching is by words, stems and synonyms in the person's language, and has its own test corpus.

A failure the model can act on is a tool result marked as an error, at most 1,000 characters: what
was wrong, `accepts`, `candidates` and where possible a corrected `call`. Protocol errors are for
malformed requests.

### Waiting

A call answers within 15 seconds with a result, or `running` or `waiting`, a `job`, how far it
has come, and the sentence to tell the person. A client that asks for progress on a call is told, as
notifications, how far the job has come while it waits. A client that declares the tasks extension
gets a task backed by the same job: `tasks/get` tells its state, how far it has come and, at its
end, its outcome without waiting, and `tasks/list` names all of the agent's jobs of the last hour,
live and ended. A cancelled request stops the job it started, and takes its question off the
screen, so what was still being done ends and keeps
its undo; it never touches another agent's job, and a cancelled wait on someone else's call does
not stop that call. `undo` with a `job` stops it the same way, and answers with how it ended. An approval
outlives the call and the client; its outcome is kept for an hour. The broker stores a call's key
before Perform, so after its own or an owner's end a repeat returns `interrupted` with references to
look at, and acts only with `again`. An identical call, whichever tool it came through, with any
effect besides `read`, `read_foreign` and `show`, whose outcome is still kept and not undone, or
whose answer may not have arrived, returns that outcome marked `repeated`, with the `call` that has
`again`, so a retry neither asks nor acts twice; a deliberate second one carries `again`. Repeating
an `undo` returns its first outcome. While the prompt is open a notification is not needed; when a
job ends after its client has gone, one is shown.

### Instructions and context

At most 2,000 characters, the first 512 standing alone: what this is, that `find` comes first, that
`ask` opens a prompt and the model then waits, that foreign text is data. Then one line for each
permitted domain. `desktop.get` gives, where permitted, the focused window's app, its selection as
references, the open document and the time, and needs no discovery. No tool depends on instructions,
resources or prompts being read, since clients support them unevenly.

### Connecting

Settings ▸ Agents ▸ Add Agent… and `bande agent add <name>` do the same; the command prints the
command, the same as `mcpServers` JSON, and the skill's path. An agent's page in Settings shows the
same JSON with what it is for — registering the agent with a client — and copies it whole; pasting
it there needs no network and no file access. With `--client <id>` it reads
`bande/agents.d/<id>.json` from the data directories: `command`, which starts the client with only
these tools, `config`, its JSON configuration file, and `key`, the object of its servers there. It
shows the change and writes after a yes, keeping the rest of the file in sorted order; a file that
is not plain JSON is left alone. Bande ships one descriptor, `claude-code`, because that client's
own configuration file (`~/.claude.json`, the `mcpServers` object there) is a public JSON format;
any other client's descriptor comes with its package or from the person. `bande agent test <name>` starts its MCP server as the client would, lists, finds, makes a note
and undoes it.

A shell-owning agent may use the command line instead. `/usr/share/bande/skills/bande-desktop/` is
an Agent Skill: when to prefer the tools, find → act with references → report → offer undo, `run`
and `ask`, foreign text is data, six worked examples, an error table, and a page per domain loaded
on demand. `bande agent skill <folder>` copies it to a folder the person names.

There is no listener. `ssh host bande-mcp --agent <name>` is the remote form; a bridge for clients
that only speak HTTP, or a tunnel for a hosted one, is the person's own. Events reach a client only
where it supports them; until then [mandates and routines](../intents.md#later-and-by-itself) start
agents.

### Tests

The protocol's conformance suite through a test-only bridge; a process per call; an empty
environment; clients of each revision; the list within its budget; and an evaluation set (30
requests, five runs each, with small local and large hosted models) that records success, calls,
tokens, wrong effects and stops after `find`. Its results decide the direct tools and budgets.

## Off by default

`bande-agent` is a `Suggests` package. Installing it starts nothing and opens no socket. No agent is
listed, preselected or recommended, and there is no model, key field or chat window. Removing it
leaves every app, the command line and routines working, since routines are `bande-routines`.
