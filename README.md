# agent-hub

A tree of agents that run on their own, and one place to talk to them.

You tell the root agent what you want, and it tells you what matters and asks what it needs to know. There is no
chat history to keep track of: you see what waits for you, and ask root about everything else.
Root creates agents below it, which create agents below them. Everything else, such as integrations,
schedules or servers, is code the agents write themselves.

## The whole model

- **An agent** is a directory, an Arch Linux container and a place in the tree. It remembers the conversation as long
  as messages keep coming. After 4 minutes of quiet, or when its context is nearly full, it is asked to take notes and
  then starts fresh. What stays are its files: a short `MEMORY.md` that it always sees, notes that it looks up, and a
  log of every run. After every 20 runs it dreams: it goes through the logs and puts its
  memory in order.
- **A message** goes from an agent to its parent, a child or an inbox. It has a number and can refer to others.
  You are root's parent.
- **A task** is a command that takes longer than 5 seconds. It continues in the background, and its end
  is a message. So an agent is never busy with waiting and always notices new messages.
- **A run** starts when an agent has new messages and ends when it has nothing left to do.
  Messages that arrive meanwhile are shown to it between two steps.
- **An inbox** is a URL that turns everything posted to it into a message to one agent. Agents create
  them and pass the URLs around freely. That is how programs, cron jobs and outside services wake an
  agent, and how agents that are far apart in the tree talk directly.

- **A voice line** is a URL for calls over WebRTC. Agents create them, like inboxes, for whoever should be able
  to talk to them.

The tree decides who is responsible: who creates, instructs, pays for and destroys an agent. Inboxes
only carry requests and information. Messages between parent and child don't need one, and nobody else
can fake them.

The hub is one program. It runs the model loop, stores messages in SQLite, and controls the
containers through the Docker socket. Agents have fourteen tools: `bash`, `wait`, `view_image`, `create_agent`, `configure_agent`,
`destroy_agent`, `list_agents`, `post_message`, `finish_messages`, `search_messages`,
`create_inbox`, `delete_inbox`, `create_voice_line` and `delete_voice_line`.

## Install

You need an x86-64 Linux machine used for nothing else, with Docker (Compose 2.23.1 or later), and a
domain pointing to it. Copy [`docker-compose.yml`](docker-compose.yml) there, put the two values
described at its top into `.env` next to it, and run `docker compose up -d`.

- **Web UI:** `https://<HUB_DOMAIN>`
- **Phone:** install the ntfy app, add the server `https://<HUB_DOMAIN>` with user `hub` and your
  password, and subscribe to the topic `ntfy-hub`.

To update, run `docker compose pull && docker compose up -d`. If there is a new agent image, the hub
recreates the containers. All other settings are listed in the compose file.

## Talking to root

The page *Home* works like a call, just in writing. It does not show the conversation, only what is open:

- **Questions**, each on its own card, with answers to choose from if there are any. Urgent ones come first.
  Answer them in any order. *You decide* leaves it to root, and *Drop* tells root that you won't answer.
- **News**, until you press *Got it*. Above each card is what it refers to.
- **What root has not finished** of what you wrote.

The box below is for everything else, also for many questions at once, such as "yes to everything about the server, and
drop the rest". Root then takes them off the page, as it does with those that are outdated. If you want to know something
from earlier, ask root. When it starts fresh, it only has its own
notes, but it can search all messages. The records are still on root's page under *Agents*: the last 100 messages, and what was said in calls.

## Models

The page *Models* lists providers, which are Anthropic or any endpoint compatible with its API, and their
models with prices. One model is the default. Agents see the enabled models and choose one for each child,
and you can change the model of any agent on its page. An agent whose model is disabled uses the default one.

Models must support tools and images. *Test* sends a small request like those of agents and checks both. If a model does not know effort or thinking, set its
effort to "don't send". The share of cached input shows whether prompt caching works. Without it, long runs
are several times as expensive. API keys are stored in `hub.db`. Claude Opus 5.6 requires 30-day data
retention in your Anthropic organization.

### With a Claude subscription

Models can also run in [Claude Code](https://code.claude.com/docs/en/overview), which uses the limits of your Claude
subscription instead of an API key:

1. On your computer, run `claude setup-token`, which shows you a token.
2. On the page *Models*, add a provider of the kind *Claude Code with your subscription* with this token, and a model to it. Press *Test*.
3. Give the model to one agent on its page, or make it the default.

Claude Code only replaces the model loop. It runs in the hub's container without any of its own tools, and uses those of the hub, so memory,
messages, budgets, secrets and logs work as always. Agents never get near the token, which is stored in `hub.db` like API keys. An agent can change between Claude Code
and an API at any time and keeps its conversation.

- The token is valid for a year. It does not tell when it expires, so the hub counts from the day you entered it, shows the date on the
  page *Models*, and tells you two weeks before. To replace it, press *Change* there.
- The limits are shared with everything else you do with the subscription. When they are used up, agents that use it retry every 5 minutes
  until they reset, and you are told once. If usage beyond the limits is turned on for your plan, it is billed.
- Budgets still count list prices. You don't pay them, but they stop an agent that runs wild.
- Each agent that is working needs a few hundred MB of RAM more, in the hub's container.
- The token is for the person who made it. Don't use it in a hub that other people use, and read
  [Anthropic's rules](https://code.claude.com/docs/en/legal-and-compliance) first.

## Files

*Attach* next to the message box sends images, other files and whole folders, as does dropping them on the page.
Agents find them in `~/received`, folders unpacked. They can send files and folders as well, to you and to each
other. You get folders as a zip file. Markdown files (up to 500 KB) open in the hub, where you can
also download them. Each file or folder can have up to 500 MB, and a message up to 10 of them.
Browsers do not tell which files are executable, so agents may have to `chmod +x` programs from your folders.

## Voice

Set up *Voice* on the page *Models* with an OpenAI API key. Then *Talk* next to the message box calls root.

[GPT-Live](https://developers.openai.com/api/docs/guides/live) listens and speaks, and the sound goes directly
between it and your browser. It is only the voice: when it needs root, root gets what was said, and answers
in the call. All that was said, also by root to the voice, is on root's page under *Calls*. What is ready after you
hang up comes as news. The voice also knows what you have not answered yet,
and root marks what you deal with in a call as done. At the start of a call with root, OpenAI gets the last and
the unanswered written messages, the end of the last call and the list of agents. It gets nothing of that on
other voice lines, only what the agent wrote for it.

During a call, *Share screen* shows the voice a screen, window or tab that you choose, until you press *Stop sharing*
or hang up. Only the voice sees it, and tells root in words what matters. It can misread small text, so send root a
screenshot if the details are important. The pictures go to OpenAI as they are: the hub cannot remove secrets from
them. Browsers on phones cannot share the screen.

With `create_voice_line`, any agent can make itself reachable for a web page, a phone number or a meeting,
for which it writes the program. The URL takes an SDP offer with `POST`, like WHIP, and needs no login. The offer
can include video, such as the screen shared in a meeting. The agent notes who gets it and how far to trust them, chooses a voice, and can get what was said every few minutes, for
example to take notes. During a call, the transcript is in its `~/logs`.

A call costs $0.05 per minute, also during silence, and $0.07 while video is shared. This counts towards the
agent's budget. It ends after 10 minutes without a word, or when the budget is used up. There can be 5 calls at the same time.

## Secrets

Never write passwords or tokens into the text of a message, because messages go to the model provider. Press
*Add secret* next to the message box instead. It is attached to your message like a file, and you don't have to name it: say
what it is in the message, or nothing if that is clear. It is never stored with the message.

It becomes a file in root's `~/secrets`. Agents name, rename and delete their secrets themselves, and pass them on to their
children and parents, also with messages. So if another agent needs one, tell root. The page of each agent shows the names.
The hub replaces the values of all secrets in everything the model reads and in the logs. Values with fewer
than 8 characters are not hidden, because they would also match ordinary text.

This prevents accidents. It does not stop an agent that was manipulated: it can use the secret, so it can
also send it somewhere or print it in another form. Give tokens as few permissions as possible.

## When something goes wrong

| What happens | What the hub does |
|---|---|
| A run fails | Repeats it after 1 and 4 minutes, then stops the agent and tells its parent |
| Root is stopped | Tells you. Post it a message to start it again |
| A daily budget is used up | Pauses that agent and everything below it until 00:00 UTC, and tells its parent |
| An agent uses 80% of its disk limit | Tells the agent |
| It uses more than the limit | Stops the agent and its container, and tells its parent |
| The machine's disk is almost full | Stops whichever agent is writing a lot, and tells you |
| A model provider fails | Agents that use it retry every 5 minutes, and you are told once |
| The context is nearly full | The agent takes notes and continues in a fresh run |
| The hub restarts | Interrupted runs carry on from their last step |

The step that was interrupted is repeated, so an action can happen twice. After two failed runs, the
last try is with a fresh context and without taking notes, because something in the old one may be the reason. The logs still
have everything.

The *Agents* page shows every message, run and command, and lets you stop agents or change limits.
Budgets are checked before each model call, so agents running at that moment can exceed them slightly.
They are calculated from list prices. Also set a spend limit in the Anthropic Console.

## Files

```
$DATA_DIR/hub.db                            agents, messages, costs, API keys of models and voice
$DATA_DIR/agents/root/home                  root's home directory
$DATA_DIR/agents/root/logs                  one text file for each run and each call
$DATA_DIR/agents/root/context.json          what it remembers of the conversation at the moment
$DATA_DIR/agents/root/claude              the same, if it runs in Claude Code
$DATA_DIR/agents/root/children/x/home       its child x, and so on
$DATA_DIR/uploads                           what you sent and got in messages, never deleted
$DATA_DIR/destroyed                         directories of destroyed agents, delete them when you like
```

**Backup:** add `RESTIC_REPOSITORY`, `RESTIC_PASSWORD` and the storage's credentials to `.env`. The
`backup` service then makes an encrypted backup every day. **Restore:** stop everything, restore the
data directory with restic, rename `backup.db` to `hub.db`, and start again.

What agents build on other machines is not part of this. They have to copy what matters into their home.

## Security

- The hub has the Docker socket, so it has full control over the machine. Agents never get it.
- Agents are root in their containers, with few capabilities. A container is not a perfect wall, so keep
  nothing else on this machine.
- Agents have full internet access, and can reach each other's network ports and the machine itself.
  Use a machine without cloud permissions attached to it.
- Everything an agent reads can try to manipulate it. Only give it credentials whose misuse you can live with.
- Whoever has the URL of a voice line can talk to its agent and spend its budget. Nobody checks who is speaking.
- Disk limits (10 GB per agent) are checked every minute, and the machine's free space every 5 seconds.
  That stops accidents, not an agent that fills the disk on purpose.

## Second hub

An agent can install another hub on another machine. Set its `PARENT_URL` to an inbox of the agent
that owns it. Its root then reports there instead of to a human, and creates an inbox for the answers.

## Code

| File | |
|---|---|
| `src/main.rs` | When agents run, what happens after a run, outgoing messages |
| `src/agent.rs` | One run: what the agent sees, and the model loop |
| `src/claude.rs` | The same in Claude Code, with a subscription |
| `src/memory.rs` | The context that carries on between runs |
| `src/tools.rs` | The tools |
| `src/docker.rs` | Containers |
| `src/task.rs`, `src/task.sh` | Commands of agents, which move to the background after 5 seconds |
| `src/models.rs` | Providers, models and how requests to them look |
| `src/voice.rs`, `src/voice.md` | Calls, and what the voice is told |
| `src/log.rs` | Log files |
| `src/secrets.rs` | Storing secrets and hiding them from the model |
| `src/images.rs` | Showing images to agents |
| `src/files.rs` | Files and folders in messages |
| `src/notes.rs` | Showing an agent's memory and notes in the web UI |
| `src/disk.rs` | Disk limits |
| `src/db.rs`, `src/schema.sql` | All state |
| `src/web.rs`, `ui/` | Web UI and the URLs of inboxes |
| `src/prompt.md` | What every agent is told. **Behavior is mostly changed here** |
| `src/dream.md` | What an agent is told when it dreams |

Tests: `cargo test`, and `tests/e2e.py`, which runs everything against a scripted model:

```bash
docker build -t agent-hub-agent agent && docker build -t agent-hub-test . && tests/e2e.py
```
