# Using Malachite

This guide is for the person who runs Malachite. It explains the desktop app and the terminal command `mlc`. Both show
the same projects, rooms and agents, so you can use either one at any time.

Contents:
[Install and start](#install-and-start) ·
[Sign-in and keys](#sign-in-and-keys) ·
[Projects, channels and forums](#projects-channels-and-forums) ·
[Agents](#agents) ·
[Giving work and steering it](#giving-work-and-steering-it) ·
[Approvals](#approvals) ·
[The scratchpad](#the-scratchpad) ·
[Image agents](#image-agents) ·
[Workflows](#workflows) ·
[Usage limits and costs](#usage-limits-and-costs) ·
[Seeing changes](#seeing-changes) ·
[Merging](#merging) ·
[Your project folder](#your-project-folder) ·
[Working with others](#working-with-others) ·
[Undo](#undo) ·
[Storage](#storage) ·
[Updates](#updates) ·
[Backup](#backup) ·
[When something is stuck](#when-something-is-stuck) ·
[Keys in the app](#keys-in-the-app)

## The idea in one minute

* You add a folder as a **project**. Malachite makes a copy of it in its own version history, on a branch called `main`.
* You start **agents** in the project. Each agent has its own branch and its own copy of the files. Agents cannot
  disturb each other, and they never change your folder.
* You talk to an agent in its **room** (a channel or a forum post).
* Finished work is **merged** into `main`. Your git branch gets it by itself.

Three programs work together. `sub-zero` keeps the others running. `mlcd` runs the agents and stores everything.
`malachite` (the app) and `mlc` (the terminal) only show it, so agents go on when you close the window.

## Install and start

**What you need**

* A Mac with Apple Silicon. For now Malachite runs only there. The plan for Linux is in [LINUX.md](LINUX.md).
* A recent stable [Rust toolchain](https://rustup.rs) and the Xcode command line tools.
* At least one model: the `claude` program, a ChatGPT plan, or an API key. You can also try Malachite without any of
  them, see [First try](#first-try-without-an-account).

**Build.** In the folder of this repository:

```sh
git submodule update --init
cargo build --release -p mlc-daemon -p mlc-cli -p mlc-subzero -p mlc-ui-app
export PATH="$PWD/target/release:$PATH"
```

Put the last line, with the full path, into your shell's start file if you want `mlc` in every terminal. Keep the
programs together in one folder: they look for each other there.

**Install the supervisor once.** Malachite does not run without it.

```sh
mlc subzero install
```

It says what it will do and asks. It writes one file, `~/Library/LaunchAgents/dev.malachite.subzero.plist`, so that
macOS starts sub-zero now and at every login. It looks after Malachite's own processes only.
`mlc subzero uninstall` takes it away again and keeps your data.

**Start.**

```sh
malachite        # the app
mlc status       # the same in the terminal: what runs, who is signed in
```

If `mlcd` is not running, both start it. After you build again, run `mlc daemon --restart` and start the app again, or
the old programs go on running.

### First try without an account

The model `mock` only repeats what you write. It shows how rooms and agents work.

```sh
mlc cat new myproj ~/code/myproj                                    # add a folder as a project
mlc agent spawn myproj -p mock --name echo --room 'myproj/#general'
mlc send --wait @echo hello
```

`malachite --mock` opens the app with invented projects and without `mlcd`.

## Sign-in and keys

| You have | Do this |
|---|---|
| A Claude plan | Install Anthropic's `claude`, run it once and sign in there. Malachite runs that program. It never reads your Claude login. |
| A ChatGPT plan | `mlc login openai` opens the browser. |
| An API key | `mlc keys set <provider> -`, then paste the key. |
| A Google Cloud project | Sign in with `gcloud auth application-default login`, then use the provider `google-cloud`. |

In the app: *Settings* (cmd-,) › *Providers*. The page lists what is connected; *Add a provider…* finds the others, by name.
Click a row for its keys or its sign-in.

```sh
mlc keys set deepseek -      # reads the key from the input, so it is not in your shell's history
mlc keys ls                  # which keys there are; only the last four characters are shown
mlc providers ls             # every provider, and how it can be reached
mlc providers show deepseek  # one provider: where to get a key, and the names of its variables
mlc models --search deepseek --detail
mlc auth                     # who is signed in
mlc keys rm deepseek default
```

* **OpenRouter** is one key for the models of many providers: `mlc keys set openrouter -`.
* Keys that stand in your shell files as plain text (`export DEEPSEEK_API_KEY="…"`) are found by themselves.
* Keys are stored in Malachite's data folder. Agents cannot read them, and they are never shown in full.
* **Web search** for agents needs a key for Brave Search (`mlc keys set brave-search -`) or Firecrawl. Agents can read a
  web page without a key.
* **Your own server** with an OpenAI-compatible address:

  ```sh
  mlc setting providers.custom '[{"name":"local","base_url":"http://127.0.0.1:8000/v1","models":["my-model"]}]'
  mlc login custom:local --api-key x        # any text, when the server wants no key
  ```

  Then use the provider `custom:local`. The setting holds the whole list, so name all your servers in it.

## Projects, channels and forums

```sh
mlc cat new myproj ~/code/myproj         # what .gitignore names is not copied
mlc ls                                   # projects, rooms, agents
mlc ch new myproj review                 # a channel
mlc ch new myproj tasks --forum          # a forum: every post is a room of its own, good for one task each
mlc ch rename 'myproj/#review' reviews
mlc cat rm myproj --yes                  # deletes the project in Malachite, with its agents; your folder stays
```

In the app: *Add project* (cmd-shift-n). The `+` of a project makes agents, channels and forums. A right click shows
what else can be done with a project, a room or an agent.

How rooms are written in the terminal: `'myproj/#review'` (with quotation marks, because of the `#`),
`'myproj/tasks/Fix the parser'`, or `@ann` for the room where Ann lives. When two projects have an `ann`, use her id from
`mlc agent ls`.

An agent can read all rooms of its own project and none of another. Two things are there from the start:

* `@chordinator` in every project. It gives work to other agents and does not write code itself. A request in a room
  without an agent goes to it.
* The project *Malachite*. Agents there build new views for the app.

## Agents

```sh
mlc agent spawn myproj -p claude-code -m sonnet --name ann
mlc agent spawn myproj -p openrouter -m deepseek/deepseek-v4.1-flash --name ben --mode full-auto
mlc agent spawn myproj -p openai --forum tasks --title "Fix the parser" --prompt "Fix the failing parser test"
mlc agent ls
```

In the app: *New agent* (cmd-n). An agent gets a channel of its own, or a post in a forum.

**On and off.** An agent stays on after its work and waits for the next message.

```sh
mlc agent off @ann       # its room, branch and files stay
mlc agent on @ann
mlc agent status myproj  # who does what
```

At most 8 agents are on at once. When you turn on another one, the agent that has rested longest is turned off.
Change it with `mlc setting agents.max_online 12`.

`mlc agent fire @ann` lets an agent go. It is not started again until `mlc agent rehire @ann`.

### Modes

The mode says what an agent may do without asking you.

| Mode | Without a question | It asks |
|---|---|---|
| `read-only` | Reading, searching, commands that change nothing | Before every change |
| `workspace-write` (the default) | Everything in its own copy: edit files, build, test, install packages | Before anything that acts outside, for example publishing a package or an unknown program. Also before it merges into `main`. |
| `full-auto` | The above, what `workspace-write` asks about, and programs that it built itself. It merges into `main` by itself when you asked for the result. | Only when Malachite cannot tell which program would run, or before writing to protected places |

```sh
mlc agent mode @ann full-auto
```

In every mode a sandbox lets commands write only to the agent's own copy and to folders for temporary files, caches
and builds. The network is open. Some programs are blocked in every mode, see [Approvals](#approvals).

### Model, effort and other settings

```sh
mlc agent set @ann --effort high
mlc agent set @ann --model openrouter:deepseek/deepseek-v4.1-flash
mlc agent set @ann --soul "Short answers."       # a text of yours about its character
```

**Effort** says how long the model thinks before it acts. Each model has its own levels, `mlc models --detail` shows
them, and some models have none. In the app it is the slider at the text field. cmd-shift-m chooses the model.

**Presets.** A preset (*Guardrails* in the app) says how much guidance an agent gets:

* *Basic*: a short text and every tool. For strong models.
* *Moderate*: strict rules and little text. For small and medium models.
* *High*: the rules, and how to build parts of Malachite's own app.

Malachite chooses one by the model. `mlc agent set @ann --guardrails moderate` chooses it yourself.

**Long conversations** are summarized for the model before its memory is full. You still see every message.

**Agents can start agents.** A helper gets its own room in the forum *spawned* and reports to the agent that started
it. The limits are two levels, 6 helpers for each agent and 24 in a project.

### Pragma

Pragma is the level above the highest effort. An agent on Pragma does small things itself. For large work it plans
phases, starts a group of agents for each phase, lets fresh agents check the work, and reports to you. This is a
[workflow](#workflows). It uses much more of your plan or your money than one agent, so the app shows the terms and asks
before it turns Pragma on.

```sh
mlc agent set @ann --effort pragma
mlc agent set @ann --effort default      # off again
```

Pragma needs a model that can use tools. An agent that another agent started cannot have it.

## Giving work and steering it

Write into the agent's room. In the app, Enter sends and shift-Enter makes a new line. In the terminal:

```sh
mlc send @ann "Fix the failing parser test"
mlc send --wait @ann "Now add a test for empty input"   # shows the answer as it is written
mlc chat @ann                                           # a conversation; Ctrl-D ends it
mlc tail @ann -n 5                                      # the last messages; -f follows
```

**What makes a good task:** what must be true at the end, where to look, and how to check it. Say it when you want the
result on `main`. Otherwise the agent offers it at the end and waits.

**While it works** you can write more. The agent gets your message when its turn ends, and a long turn ends early for
it. The stop button at the text field ends the turn at once.

**In another room**, name the agent: `@ann look at this`. It answers in its own room.

A message with a name in it goes to that agent alone, also when you write it in somebody else's room. "Send your notes
to @ann" in Ben's room reaches Ann, not Ben. Write "ann" without the `@`, or name both. In the terminal, `mlc send` says
who got it.

**An agent that is off gets no message.** `mlc send` says so and ends with exit code 3:

```
$ mlc send @ben "are you there"
not delivered, only kept in myproj/#ben (msg_01MAH026518TGRWT262TZ250TH)
ben is offline and did not get this message. Bring it online with `/agent on @ben`, or `mlc agent on @ben` in a terminal.
It is not handed over later: send it again after that.
```

**A goal** keeps an agent at work: each time it stops, it is asked to go on until the goal is met. **A nudge** asks it
at fixed times.

```sh
mlc goal set @ann "every test passes"
mlc goal ls
mlc goal clear @ann
mlc nudge set @ann every 30 minutes
mlc nudge off @ann
```

In the app, type `/` in the text field to see these and other commands, also `/schedule` for a command at fixed times
and `/compact` to summarize a long conversation now.

**Files between agents.** Agents of a project can send each other files and folders. You see one line, such as "ann sent
2 files to ben". A click shows them in the Finder.

## Approvals

Most work needs no question, because an agent changes only its own copy and the sandbox holds it there. You are asked
when a command acts on something outside, when Malachite does not know a program, or when an agent in `workspace-write`
wants to put its work on `main`.

In the app the question is a card in the room: *Allow once*, *Always allow* (in this project), or *Deny*. cmd-shift-a
lists all open questions. In the terminal:

```
$ mlc perm ls
ID                               AGENT  WANTS TO           WHY                                                STATE    ASKED
perm_01MAH02HVG4ZJ17RCNMQJ29VJS  ben    run `npm publish`  `npm publish` affects state outside the workspace  pending  just now
answer with `mlc perm allow <id> [--always]` or `mlc perm deny <id>`
```

`mlc perm deny <id> --reason "not yet"` also tells the agent why.

You do not have to hurry. After two minutes the agent goes on with something else, and the question stays open. If you
allow it later, the agent is told, and runs the command only if it still needs it.

**Allow or block ahead of time:**

```sh
mlc policy check myproj 'npm publish'                        # what would happen: allow, ask or deny
mlc policy approvals add "brew install" --project myproj     # also --agent @ann, or --everywhere
mlc policy approvals ls
mlc policy approvals revoke 1                                # the number from the list
mlc policy block "git push --force*" --instead "Push normally."
mlc policy blocks                                            # everything that is blocked, and what agents do instead
```

**Always blocked**, also when you would allow it: `rm`, `sudo`, `kill`, `dd` and others that delete, take over the
machine or change its security. Agents have safe tools instead. For example, they delete files with a tool that can be
undone. Places with passwords and keys, such as `~/.ssh` or your shell files, are closed to them too.

The same is in the app under *Settings › Permissions*.

## The scratchpad

Agents often write a small program to check something. They run it with the tool *Code*, without a question. The
programs are in the folder `.scratch/code` of the agent's copy. That folder is never committed, so it does not reach
`main`. The program itself runs in the agent's copy, so a file it writes there is part of the agent's work like any
other.

## Image agents

An image agent is an agent on a model that makes pictures. It draws what you write and does nothing else.

```sh
mlc models --search image --detail       # models with "draw" in CAPS make pictures
```

You need a key for such a model, for example on OpenRouter. Then there are two ways:

* **You ask.** Start an agent on the model and describe the picture. Attach a picture to change it or to use it as an
  example.
* **An agent asks.** Tell a normal agent that it needs a picture. It starts an image agent, gives it a description, up to
  8 pictures as examples, and asks for one to four versions. The files come into its own copy, in `generated/` or under
  the name it chose.

*Open View › Gallery* (cmd-t) shows all pictures of a project. Click one to see it large. `A` approves it, and `R`
rejects it with a note that goes to the agent.

When the provider's limit is reached, the request waits and is drawn after the reset. A picture that was made and paid
for is kept, also when you turn the agent off meanwhile.

A model that cannot see pictures gets a description from a helper model. `mlc helpers` shows which one, and what else is
missing.

## Workflows

An agent on [Pragma](#pragma) starts a workflow by itself when the work is large. You see it as a card in the room, with
its phases, agents and open questions. In the terminal:

```
$ mlc workflow show wf_01MAH042R5BN4SJ9628PKTJ72P
docs-and-tests waiting  wf_01MAH042R5BN4SJ9628PKTJ72P  2 of 3 tasks done  started 1m ago
Phase 2 of 2: join, 5 agents so far
goal: The price code is explained and its label has a test.
workers: custom:demo:small, up to 1 at once
needs you: index says that it cannot be done. I could not find the price page.
  mlc workflow decide wf_01MAH042R5BN4SJ9628PKTJ72P index retry|accept|skip
```

```sh
mlc workflow ls
mlc workflow pause <id>                    # agents stop, nothing is lost
mlc workflow resume <id>
mlc workflow limit <id> --at-once 4        # agents above it finish their turn, then wait
mlc workflow limit <id> --budget 20        # dollars, or none
mlc workflow decide <id> <task> retry --note "the page is docs/price.md"
mlc workflow cancel <id>                   # what the agents committed stays on their branches
```

* A task that fails is tried again by a fresh agent. Then the agent on Pragma decides, and it asks you if it cannot.
* Finished tasks are merged into the branch of the agent on Pragma. From there the work reaches `main` like any other.
* At the end there is a report. It says what was checked and what nobody checked.

**Limits** (*Settings › Agents & context › Pragma*, or `mlc setting <name> <number>`):

| Setting | Start value | Meaning |
|---|---|---|
| `agents.pragma.max_parallel` | 40 | Agents at once, 1 to 64. Fewer work when the Mac has no memory for more. |
| `agents.pragma.max_agents` | 300 | Agents in one workflow, checks and second tries included |
| `agents.pragma.budget_usd` | 50 | Dollars on API keys. At this sum the workflow pauses and asks. `none` for no limit. |
| `agents.pragma.review_rounds` | 3 | How often fresh agents may check the work. 0 for no checks. |
| `agents.pragma.builds` | by the Mac | Builds and test runs at once |

One plan has at most 200 tasks in 20 phases. The budget counts only dollars on API keys, not what a plan such as Claude
or ChatGPT uses. When the price of a model is not known, the budget cannot stop the workflow. The workflow says so.

You can also start a workflow from your own file: `mlc workflow start plan.json --agent @ann`. Ann must be on Pragma. A
short file to begin with is in [specs/pragma.md](specs/pragma.md#42-starting-what-is-refused-in-this-order). If the file
has a mistake, nothing starts, and the message says what is wrong.

## Usage limits and costs

```sh
mlc usage                                # limits of your plans, dollars on keys, who waits
```

When a provider says that a limit is reached, the agent waits and goes on by itself after the reset. Nothing is lost.
Its room shows the time:

```
_(Paused: demo's limit. Resumes at 3:42 am.)_
```

```sh
mlc usage resume @ann                    # try now
mlc usage cancel @ann                    # stop waiting
mlc usage pause on --at 90               # let agents on a plan wait when 90 % is used
mlc usage pause off
mlc usage cap set --default 5            # at most 5 dollars for each agent on an API key
mlc usage cap set --agent @ann 2.50
mlc usage cap set --swarm @ann 10        # an agent and all agents it started, together
mlc usage cap
```

An agent that reaches its cap stops and says why. Raise the cap, then `mlc usage resume @ann`. Caps count only dollars
that are known: an agent on a plan never reaches one.

## Seeing changes

* In the chat every commit of an agent is a line with its files.
* The view *Diff* shows the branches of a project, the history of each and the changes in colour. *Files* shows the files
  themselves, *Orchestration* shows which agent started which. Open any view with cmd-t.

```sh
mlc vcs branches myproj
mlc vcs log myproj
mlc vcs diff myproj agent/ann-dfvm           # the last change on a branch; --stat for the file names only
mlc search myproj total                      # find a function or type
mlc grep myproj 'TAX'
```

`mlc search` and `mlc grep` look in [your project folder](#your-project-folder).

Agents commit by themselves at the end of a turn. Text in the app can be selected with the mouse and copied with cmd-c.

## Merging

Work is on the agent's branch until it is merged into `main`.

* **The agent does it** when you ask for it. In `workspace-write` you see one question, "Merge … into main: N files".
  Afterwards a line in the room says which files changed and how to undo it.
* **You do it** in the terminal with `mlc merge`. The app does not merge. It shows the command to copy.

Go to your project folder first, or add `--project myproj`.

```
$ mlc merge
Work that is not on main (myproj)
  agent/ben-wgt9  ben  just now  1 file  clean       round every price to cents
  agent/ann-dfvm  ann  just now  1 file  1 conflict  a coupon lowers the price before tax

Merge one: mlc merge agent/ben-wgt9
```

*clean* means that it goes in without a question:

```
$ mlc merge @ben
Merged agent/ben-wgt9 into main: 1 file changed.
  src/price.py
Undo: mlc vcs undo myproj --change db6175b08f28
It is in your git branch main, too.
```

A *conflict* means that two sides changed the same lines. You choose who settles it:

```
$ mlc merge @ann
1 file conflicts in merging agent/ann-dfvm into main:
  src/price.py  both changed it

  r  resolve here
  a  let ann settle it: ann decides the files and puts the result on main
  l  leave it for now
```

With `r` you see one conflict after the other, in colour:

```
 Merging agent/ann-dfvm into main                                0 of 1 settled
 src/price.py                                           conflict 1 of 1, line 6
────────────────────────────────────────────────────────────────────────────────
         │ def net(items):
 Current change  main, ben, just now: round every price to cents
 c     6 │     return sum(round(i["price"], 2) for i in items)
 Incoming change  agent/ann-dfvm, ann, just now: a coupon lowers the price befo…
 i     6 │     # A coupon lowers the price before tax.
 i     7 │     return sum(i["price"] - i.get("discount", 0) for i in items)
         │
         │ def total(items):
────────────────────────────────────────────────────────────────────────────────
 c current   i incoming   b both   e edit   n/p next, previous   u undo
 f whole file   a leave to ann   q save and quit   ? help
```

* **Current** is what `main` has now. **Incoming** is what the branch brings.
* In this example neither side is right alone, and both lines together would be wrong. `e` opens the file in your editor
  (the program in `$EDITOR`), so that you can write the line that does both.
* When every conflict has an answer, you see the result and confirm it with Enter. Until then `main` does not change.
* `q` or Ctrl-C keeps your choices. The same command goes on where you stopped.

**Without questions**, for scripts:

```sh
mlc merge @ann --incoming src/price.py --continue      # also --current, --both, --resolve-with <my file> <path>
mlc merge @ann --agent                                 # leave it to Ann
mlc merge @ann --abort                                 # give it up
```

Exit code 2 means that the merge is not finished: files wait for a decision, or for `--continue`. After a workflow,
`mlc merge` lists the branches of its agents too. Their finished work is already in the branch of the agent on Pragma,
so merge that one.

## Your project folder

**If it is a git repository, there is nothing to do.** Malachite keeps `main` and your git branch the same:

* What lands on `main` is committed to your git branch a moment later, and your files follow. The commit has your name, and your
  signature if you sign yours.
* What you commit with git comes to `main`, so that new agents start from it.

It is the branch that was checked out when you made the project. While you work on another one, only the branch moves and
your files stay. Malachite never pushes.

Nothing of yours is overwritten. If a file that you have not committed is in the way, nothing moves, and #general says which
one it is. Commit it or put it aside (`git stash -u`); the rest happens by itself. If you and an agent changed the same lines,
`mlc merge git` settles it.

```sh
mlc vcs sync                          # do it now, and say where the two stand
mlc vcs sync --branch develop         # this git branch goes with main from now on
mlc vcs sync --off                    # keep them apart; `mlc vcs sync` turns it on again
```

**What you have not committed with git** agents do not see. To give it to them:

```sh
mlc vcs status                        # what you changed
mlc vcs commit -m "a line in the readme"
```

That is a commit in your git branch, too. In a folder without git it is the only way, and Malachite changes nothing there.
`git init` and a first commit are enough to have the rest.

**The work of one agent as a git branch**, before it is on `main`:

```sh
mlc vcs export myproj -b agent/ann-dfvm        # the git branch malachite/agent/ann-dfvm
git diff main...malachite/agent/ann-dfvm
```

## Working with others

A hub is a website where a team keeps its projects and looks at each other's work. Make an access token there, then:

```sh
mlc login https://hub.example.com                          # asks for the token, once per hub
mlc vcs remote myproj https://hub.example.com/me/myproj    # put a project of yours there ...
mlc vcs push myproj
mlc cat clone https://hub.example.com/ann/theirs           # ... or get one from there, into ./theirs
```

From then on `mlc vcs pull` brings in what others have pushed, and `mlc vcs push` sends what is on `main`. In the folder of
the project they need no name.

* **Both changed the same lines?** `pull` asks you about them like `mlc merge`. If somebody pushed before you, `push` says to
  pull first.
* **For a pull request** push the branch of the agent, then open the request on the website:
  `mlc vcs push myproj --branch agent/ann-dfvm`.
* **`--force` drops changes**: `push --force` those that only the hub has, `pull --force` those that only you have. When
  somebody else did that, the next `push` or `pull` stops and names both ways out.
* **To sign what you push**: `mlc setting vcs.signing_key ~/.ssh/id_ed25519`, or the id of a gpg key. Add the public key to your
  account on the website.
* `mlc logout https://hub.example.com` forgets the token.

The folder of a cloned project is a git repository like your own: what you commit there goes to `main`. How to run a hub
yourself is in [specs/remotes.md](specs/remotes.md).

## Undo

Every merge prints its own undo command. It also works when other work has come after it.

```
$ mlc vcs undo myproj --change 255c6a623172
undid change 255c6a623172 on main → 590b7cb26f6e  undo "merge agent/ann-dfvm into main"
Bring it back: mlc vcs undo myproj --change 590b7cb26f6e
```

* Use the id from the message or from `mlc vcs log myproj`. Without `--change` the last change of `main` is removed, and
  each further call goes one step back, as far as an empty project.
* The agent whose work you took back is told.
* Your git branch gets the undo as a commit that reverses the other one. What came from your own commits you take back
  there (`git revert`), and `main` follows.

## Storage

*Settings › Storage* shows what Malachite uses, by kind and by project, and what can go. In the terminal:

```sh
mlc storage                              # the first look can take a minute
mlc storage of all --project myproj      # who holds how much
mlc storage clean --dry-run              # what could go
mlc storage clean                        # shows the list, then asks once
mlc storage auto on                      # clean builds by itself when the disk is nearly full; off at the start
```

Cleaning removes only what can be made again or is saved in the history. It takes nothing from an agent at work, and it
names files that are saved nowhere else and keeps them. The files of a stopped agent can be put away. They come back when
the agent is turned on.

### Builds

Builds are often the largest part. You choose how much space they may take:

| Level | What happens |
|---|---|
| `fastest` | Nothing is compressed. No agent waits for a build. |
| `balanced` (the default) | A build that was not used for an hour is compressed. |
| `small` | A build is compressed as soon as its agent rests, and more tightly. The next build takes a little longer. |
| `smallest` | A build is deleted when its agent stops. The agent builds again when it goes on. |

A compressed build is restored before the next command that needs it. That takes seconds. Finished results, such as a
program or an app, are kept at every level. Only a deleted build takes no space. A build that takes less than 8 MB, or that
shares most of its files with others, is not compressed, and one under 1 MB is not listed.

```sh
mlc storage builds                                 # what builds take, and what was saved
mlc storage builds estimate                        # what each level would take on this Mac; an estimate
mlc storage builds set small
mlc storage builds set fastest --language rust     # one language; or --project myproj
mlc storage builds set --limit 20                  # at most 20 GB for all builds; the oldest are deleted first
mlc storage builds restore @ann                    # bring compressed builds back now; without a name, all of them
```

Agents never need the last command: a compressed folder comes back by itself for every agent of the project that uses
it. You need it to look into such a folder in the Finder or a terminal. It stays there for at least an hour. Run it
without a name before you go back to an older version of Malachite, because that one cannot read compressed builds.

### Languages

Malachite has a file for each common language. It says which folders are builds and how they are made again. That is how
it knows what may be compressed or deleted.

```sh
mlc storage languages                    # what it knows
mlc storage languages show rust
mlc storage languages --caches           # the shared caches on this Mac and how to clear them
```

It never clears those shared caches, because other programs use them too. A tool that Malachite does not know is learned
after a while. Such a build is compressed, and deleted only when Malachite has seen that the tool makes it again. You can
add a file of your own with `mlc storage languages add <file>`.

## Updates

If you build Malachite yourself, get the new code, build it, then:

```sh
mlc daemon --restart
mlc version          # do the programs fit together?
```

Then quit the app (cmd-q) and start it again. Agents that were at work go on after the restart.

Malachite can also install signed releases by itself (`mlc update status`, `check`, `apply`, `rollback`, or *Settings ›
Updates*). This is off now: there is no address for releases yet, and no key to check them with. How it works is
in [specs/updates.md](specs/updates.md).

## Backup

Everything is in one folder: `~/Library/Application Support/malachite`. It holds the conversations, the history of every
project, the agents' files, the settings and the **keys**. So keep a copy of it as safe as the keys themselves.

```sh
mlc daemon --stop
rsync -a --exclude '*.sock' "$HOME/Library/Application Support/malachite/" /Volumes/Backup/malachite
mlc daemon
```

Stop `mlcd` first, or the copy may not be complete. The copy can be larger than what `mlc storage` shows, because files
that agents share are copied for each of them. To go back, stop `mlcd`, put the folder back in its place and start `mlcd`
again.

Your project folders are not in it. Back them up as before.

## When something is stuck

| What you see | What to do |
|---|---|
| Anything unclear | `mlc status` shows what runs, `mlc agent ls` what each agent does. |
| "Malachite refuses to run without sub-zero" | `mlc subzero status`, then `mlc subzero install`. |
| The app is not connected, or `mlcd` does not answer | `mlc daemon --restart`. The reason is in `mlcd.log` in the data folder. `mlc sz daemons` shows how often it was restarted. |
| An agent does nothing | `mlc perm ls`: does it wait for you? `mlc usage`: does it wait for a limit? |
| An agent does the wrong thing | Press stop, or `mlc agent off @ann --confirm`. Then say what you want. |
| An agent shows an error | Write to it. That starts it again, and it gets your message. If the cause is still there, it says so. |
| An agent repeats itself or forgets | `/compact` in the app, or `mlc agent summarize @ann`. For a new subject, use a new agent. |
| An agent has old files | Commit your changes (`mlc vcs commit`), then ask it to bring `main` into its branch. |
| "main already has everything" | The agent has not changed or not committed anything. Look at `mlc vcs log myproj --branch <branch>`. |
| A workflow stands still | `mlc workflow show <id>` says what it waits for and which command answers it. |
| The disk is full | `mlc storage clean`. |
| A program runs too long | `mlc sz ps` lists what Malachite started, and `mlc sz kill <pid>` ends one. |
| The app says that `mlcd` is older | `mlc daemon --restart` after a build, then start the app again. |

Every command explains itself with `--help`. With `--json` it prints data for scripts.

## Keys in the app

| Key | What it does |
|---|---|
| cmd-k | Go to a room or an agent |
| cmd-n, cmd-shift-n | New agent, new project |
| cmd-shift-p | New channel or forum |
| cmd-t | Open a view |
| cmd-shift-a | Open approvals |
| cmd-shift-e | Files |
| cmd-shift-t | Terminal |
| cmd-shift-m | Choose the model |
| cmd-/ | Saved prompts |
| cmd-\ | Split the view |
| cmd-w | Close the view |
| cmd-, | Settings; there cmd-1 to cmd-9 choose the page (no page has cmd-3) |
| cmd-+, cmd--, cmd-0 | Larger, smaller, normal size |

*View › Reset Layout* brings the first arrangement back.
