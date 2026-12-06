# Replica

Replica keeps files in sync between folders on one Mac. Its YAML config defines jobs. Each job lists its sides, with patterns that pair up copies of the same file. A job also has a flow and a resolver. The flow sets the directions in which edits, new files, and deletions travel. When sides disagree, the resolver picks a winner.

Replica runs a cycle once per interval, or sooner when the filesystem reports a change. In a cycle it lists the files at each location. It compares each file with the record it made after the last sync. Next it decides what each location should hold and writes, deletes, or archives files to match. While read-only mode is on, replica reports its plans but changes no files.


## Patterns

Sides are written as patterns. A pattern is an absolute path with variables in braces:

    ~/Desktop/mylibrary/{path...}
    ~/scripts/skills/{name}.md
    ~/.claude/skills/{name}/SKILL.md
    ~/Desktop/Projects/{project}/docs/style/main_style.md
    /etc/nginx/conf.d/default.conf

`{name}` matches a single path segment. `{name...}` matches one or more segments. A pattern ending in `/` is short for `/{path...}`. For example, `~/Desktop/mylibrary/` covers the whole tree. A pattern without variables stands for a single file. Patterns may hold at most one `{name...}` variable and at most one variable per segment. With these limits, a path matches a pattern in only one way. If replica substitutes the values back into the pattern, it gets the original path.

Constraints after a colon limit the values a variable may match. A constraint can be a glob like `{file: *.js}` or `{path...: docs/**/*.md}`, or a regular expression between tildes like `{date: ~\d{4}-\d\d-\d\d~}`. A leading `!` negates either kind. Constraints can also go in the job's `where` block, keyed by variable name, to keep long patterns readable.

The literal part of a pattern before its first variable is the pattern's root. Replica walks the tree below the root to find matching files. Each location's tree must stay clear of other locations, the state folder, and the log files.


## Sides, keys, and locations

Jobs have at least two sides. When a variable appears on all the sides of a job, it is an identity variable. The values of a file's identity variables make up its key. Files on different sides with the same key are copies of each other. For example, the patterns `~/scripts/skills/{name}.md` and `~/.claude/skills/{name}/SKILL.md` pair `prose.md` with `prose/SKILL.md`. A job without variables has a single key. This lets a job pair two files with different names.

Split variables may appear on only some of the sides. A job lists them under `split`. On a split side, replica makes a location for each matching directory on disk. For example, `${projects}/{project}/docs/style.md` with `split: [project]` gives the side a location for each project folder. A side can also list several patterns, or a map from labels to patterns. Each pattern in the list or map becomes a location of its own. The loader rejects a variable that appears on some sides and is missing from `split`, since that is usually a typo.

Locations have ids. An id is the side name followed by the label or the split values in brackets, as in `dest[project=alpha]`. The database keeps a location's records under its id, along with the pattern behind the id. When that pattern changes, replica reports the location as moved, drops its old records, and starts the location fresh.

To find a job's keys, replica walks each location from its root and matches the files against the pattern. Files matching an `ignore` glob are left out. Replica also adds each key it has records for, even when the files are gone, to catch deletions. When a location's pattern can no longer place a key, for example after a constraint is narrowed, replica drops the key and its records.


## Records and transitions

For each key at each location, the database keeps a record from the last sync:

- a snapshot, with the file's modification time, size, and BLAKE3 hash
- a deletion record, if the file was deleted there
- nothing, if replica has yet to find the file there

Replica writes a deletion record only after it deletes a file or finds a recorded file missing. A location where the file was absent all along keeps no record.

In each cycle, replica looks at the file at each location. If the modification time and size match the record, it reuses the recorded hash in place of reading the file. It then classifies the change since the record as one of these transitions:

- unchanged
- appeared: no record, and the file is present
- recreated: a deletion record, and the file is present
- edited: a snapshot, and the file is present with a different hash
- disappeared: a snapshot, and the file is missing
- unreadable: the path holds something that replica is unable to read as a regular file

Replica skips a key when all of its locations are unchanged.


## Flow and resolver

Flow statements describe a graph over the sides of a job. Each edge carries some of the kinds `edit`, `create`, and `delete`:

    source <-> dest [edit create]
    source -> dest [edit create delete]
    {a, b} -> c [edit]

An arrow without brackets carries `edit` and `create`. The word `all` stands for all three kinds. Statements are separated by semicolons. Edges of the same kind chain together: under `a -> b; b -> c`, an edit at `a` reaches `c`. Locations of the same side exchange changes only when the flow leads from that side back to itself, as it does with `a <-> b`.

The resolver settles disagreements between sides. The rule `a > b` prefers content from `a`. `a newer b` prefers the newer file, `a larger b` the larger one, and `a name b` the file whose name sorts first. A bare property such as `newer` applies to any pair of sides. Replica tries the rules in order and moves on to the next rule when two files tie on a property. When no rule decides, replica skips the location, reports a conflict, and shows it on the dashboard until someone settles it.


## Deciding a key

Replica decides a key from the transitions at its locations and from the job's flow, in these steps:

1. Changed locations make proposals. An edited or recreated location proposes its content. A location where the file disappeared proposes deleting it. Where a file appeared, the location proposes its content only while no location has a record of the key yet. Otherwise the new file counts as a newcomer, with no proposal.

2. A proposal travels to other locations along flow edges of the matching kind. Content travels along `edit` edges to a location that has the file, and along `create` edges to a location without it. A deletion travels along `delete` edges. An unreadable location accepts content along both `edit` and `create` edges, since replica has no way to tell whether the file exists there.

3. Replica skips an unreadable location. It also skips any location whose proposal travels to the unreadable one, since the unreadable file might hold a competing change. A skipped location keeps its old record. Replica decides its change again once the unreadable file becomes readable.

4. For each location, replica gathers the peer proposals that reach it. These are the location's candidates. The location's own proposal joins them if the flow carries it back to one of those peers. As a result, a two-way edge produces a conflict when both ends change, while on a one-way edge the upstream change overwrites the downstream one.

5. When a location has no candidates but its own proposal reaches a peer, the location keeps its current state. Its proposal is handled at the peers it reaches.

6. When a location has no candidates and no proposal that reaches a peer, replica turns to the settled peers. A settled peer has a file that still matches its snapshot. If the flow carries a settled peer's content to the location, that content becomes a candidate. In this way replica restores a deleted file along a `create` edge, fills in a newcomer, and reverts a downstream edit with no edge to leave by.

7. With no candidates at all, the location keeps its current state. If all the candidates agree, the location takes their value. Otherwise the resolver picks a winner. When none of the resolver rules decides, replica skips the location and reports a conflict.

8. Replica writes the decided content to each location where the file differs from it. At each location that should end up without the file, it deletes the file.

After the plan runs, the executor updates the record of each location it decided:

- the snapshot of the content it wrote
- a deletion record where it deleted a file or found a recorded file missing
- otherwise, the snapshot it observed

Skipped locations keep their old records and are marked unresolved. Replica decides an unresolved key again on each cycle to keep the conflict visible. When a key is missing at all of its locations, replica clears its records.


## Applying a plan

The executor applies a plan in the stages below and stops at the first stage that fails.

1. Stage. The executor copies the content for each write into the blob store, under its hash. It reads the content from a location where the file was observed with that hash. If that file has changed since, the executor aborts the plan. Transforms run at this stage, on the staged blob. Since all writes read from the blob store, their order within a plan makes no difference.

2. Archive. The executor copies each file about to be overwritten or deleted into the blob store. An archive row records where the file came from and why it was archived.

3. Journal. The executor writes the plan to the journal, a row in the `intent` table. It then places a marker named `<file>.replica.tmp` beside each file about to be created or deleted.

4. Write. The executor writes each file to a temporary file in the target folder and renames it into place. With `copy_times` on, the new file gets the modification time of its source. Deletes remove the file.

5. Commit. In a single transaction, the executor replaces the records, marks skipped locations unresolved, and deletes the journal row. It removes the markers at the same time.

If a stage fails, the executor removes the markers and the journal row but leaves the records as they were. The next cycle then plans the key again. At startup, replica looks for journal rows left by a process that stopped partway through a plan. It reports each of those plans as interrupted and removes the row. The next cycle decides the key again from what is on disk.

The archive has a size limit, set by `archive.max_size`. When the archive grows past the limit, replica deletes the oldest revisions of the job with the most archived bytes until the archive fits again.


## State

The state folder holds `state.db`, the `blobs/` folder, a lock file, and by default the logs. The database has these tables:

- `setting`: the schema version and the saved read-only flags
- `job`: name and policy fingerprint
- `location`: id, pattern, last seen
- `record`: the record for each job, key, and location
- `unresolved`: skipped locations and their reasons
- `intent`: the journal of plans in progress
- `archive`: archived revisions, pointing into the blob store

On the first cycle over an empty state folder, replica has no records. Identical files get recorded as they are. Files that differ go to the resolver, or get skipped as conflicts.

Each job has a fingerprint, a hash of the settings that affect decisions: the patterns and constraints, the flow and resolver, the ignore list, and the transforms. When the fingerprint changes, replica decides each key again instead of skipping settled ones. It keeps doing so until a cycle runs with read-only mode off and stores the new fingerprint.

Read-only mode persists across restarts. When someone turns it on or off from the dashboard or the command line, replica saves a flag in the database. At startup, read-only mode is on for a job if the saved flags or the config turn it on, for that job or for all jobs. The top-level `read_only: true`, or the `--read-only` option of `replica run`, also saves the flag for all jobs. Replica then stays read-only across restarts until someone turns the mode off.


## Running

Replica runs a full cycle at startup and once per `interval` after that. With `watch` on, it asks the operating system, through the `notify` crate, to report changes under each root. When a change arrives, replica marks the job dirty. Once `watch_delay` has passed without further changes, it runs a cycle over the dirty jobs alone. The scheduled cycles still scan everything and catch any change the watcher misses within one interval. Notifications also arrive for replica's own writes. The next cycle finds those files unchanged and does nothing with them.

Replica reports a lasting condition, such as a conflict, when it first appears and again whenever it changes. Replica stays quiet about it in between.

Replica runs as a launchd service. `replica start` writes the service's property list and has launchd start replica now and at each login. `replica stop` unloads the service. It stays off, even across logins, until the next `replica start`. `replica restart` asks launchd to stop replica and start it again.

The dashboard has buttons for sync, pause, resume, restart, and stop. The `sync`, `pause`, and `resume` commands send the same requests over the dashboard port. The restart button first checks that the config still loads. Replica then exits with status 1 to make launchd start it again. The stop button makes replica exit with status 0. After a clean exit, launchd leaves replica stopped. On a stop, a restart, or SIGTERM, replica first finishes the key it is applying. A change to read-only mode takes effect from the next job of a running cycle.


## Configuration

    state: ~/scripts/replica/live
    interval: 1m  # default 30s
    watch: true
    watch_delay: 2s
    read_only: false
    ignore: ["**/.DS_Store"]
    archive: { max_size: 100MB }
    dashboard: { port: 18516, recent_events: 200, refresh: 10 }
    include: ["jobs/*.yaml"]
    vars: { projects: ~/Desktop/Projects }
    profiles: { ... }
    jobs: { ... }

Paths must be absolute or start with `~`, since launchd runs replica from `/`. The `dashboard` section is optional. Without it, replica serves no dashboard. Status, history, and the control commands then have nothing to connect to.

Config variables are written `${name}`. Replica expands them in each string of a job after merging in the job's profiles. `${job}` expands to the job's name. `${state}` expands to the state folder. The loader leaves path variables in plain braces for the patterns. An undefined variable is an error.

Profiles are bundles of job fields. A job lists its profiles under `profile`. The loader deep-merges the `default` profile into all jobs first, then each listed profile in order, then the job's own fields. Later layers override earlier ones. A profile may list profiles of its own.

`include` lists files or globs to load as well, relative to the config file. An included file may define `vars`, `profiles`, `jobs`, and `ignore`. A name defined twice is an error.

Jobs look like this:

    sides:
        source: ~/Desktop/mylibrary/
        dest: ~/scripts/desktop-library/
    where: { path: "*.js" }
    split: [project]
    flow: "source <-> dest [edit create]"
    resolve: "source newer dest"
    ignore: ["*.tmp"]
    copy_times: true
    read_only: false
    watch: true
    log: ${state}/logs/${job}.log
    each: { ... }
    on: { ... }
    transform: { ... }

`sides` maps each side name to a pattern, a list of patterns, or a map from labels to patterns. `each` maps variable names to lists of values. The loader makes a copy of the job for each combination of values, named like `job-value`. `each` suits jobs that share a form but need their own read-only switches, logs, and history.

The loader checks the patterns and constraints. It also checks that the variables are consistent across the sides, that the flow and resolver parse and refer to declared sides, and that the roots stay apart. It reports the first problem it finds, along with the job and field where the problem came from. `replica check` runs the same checks without starting replica.


## Actions and transforms

`on` maps event kinds to shell commands:

    on:
        changed: "make -C ~/scripts/site"
        synced: "scp ${path} host:backup/${job}/"
        conflict: "osascript -e 'display notification \"${key}\" with title \"replica conflict\"'"

`changed` runs once per cycle in which the job applied at least one operation. `synced` runs once per operation, with `${key}`, `${path}`, `${location}`, `${side}`, and `${op}` filled in. `blocked` runs when read-only mode stops a key's plan. `conflict` runs when replica skips locations of a key for a conflict or an unreadable file. `error` runs when deciding or applying a key fails. `blocked`, `conflict`, and `error` run again whenever the plan, the reason, or the error changes.

Replica runs the commands through `sh -c` from the state folder. The same variables go into the environment as `REPLICA_KEY`, `REPLICA_PATH`, and so on. A command gets killed after a minute, unless its entry sets a `timeout`. A failed command is logged and leaves the sync unaffected.

`transform` maps an edge to a command that rewrites content on the way:

    transform:
        "src -> out": "sassc ${in} ${out}"

The executor runs the command on the staged blob, stores the output as a new blob, and writes that blob to the receiving side. The record at the receiving side holds the hash of the output. The receiving side must have no outgoing edges in the flow, since replica has no way to map transformed content back.


## Interfaces

    replica start
    replica stop
    replica restart
    replica status [--json]
    replica sync | pause | resume
    replica read-only on|off [JOB]
    replica history JOB [--json]
    replica check
    replica explain [JOB]
    replica plan [JOB]
    replica forget JOB LOCATION
    replica run [--once] [--read-only]

Commands read the config given with `--config PATH`. Without that option, they read `config.yaml` in the folder replica was installed from. `status`, `history`, and the control commands talk to the running replica over the dashboard port. They take the port from the config, or from `--port N`.

`check` loads the config and reports problems. `explain` shows how replica reads each job: its profiles and variables, its patterns with their roots, its locations, the flow closure, and the resolver. `plan` lists the operations of the next sync and changes nothing. `forget` drops the records of a location, given by id, after the folder behind it was replaced instead of moved. Run `forget` only while replica is stopped.

The dashboard listens on loopback and refuses control requests from other hosts and origins. `GET /` shows each job's locations, the state of each key, the waiting plan or the reason a location was skipped, and the recent events. `GET /status.json` gives the process state, whether all jobs are read-only, the counters, the watch state, and an entry for each job with its state: `error`, `unavailable`, `waiting`, `blocked`, `degraded`, `folder missing`, or `in sync`. `GET /history?job=NAME` lists archived revisions with download links. The controls use the POST routes `/sync`, `/pause`, `/resume`, `/restart`, `/stop`, and `/read-only?to=on|off[&job=NAME]`. While a cycle is running, the page shows the report from the previous cycle and says so.

Replica writes each event to standard error and, if the job has a `log`, to that file. The dashboard keeps the most recent events in memory, up to `recent_events` of them.


## Source layout

- `src/pattern.rs`: patterns, constraints, matching, and substitution
- `src/side.rs`: sides, keys, locations, and the key walk
- `src/observe.rs`: snapshots, records, and transitions
- `src/flow.rs`: flow statements and resolver rules
- `src/decide.rs`: the decision steps
- `src/apply.rs`: the executor
- `src/disk.rs`: file operations behind the `Disk` trait, with `Local` for the local filesystem
- `src/blobs.rs`, `src/store.rs`: the blob store and the SQLite database
- `src/engine.rs`: cycles, key discovery, reports, and read-only mode
- `src/event.rs`, `src/action.rs`, `src/watch.rs`: events, shell commands, and filesystem notifications
- `src/service.rs`: the launchd service behind `start`, `stop`, and `restart`
- `src/config/`: the YAML form, variables, profiles, includes, `each`, and validation
- `src/dashboard/`: the HTTP server, pages, and `status.json`
- `src/cli.rs`, `src/main.rs`: the subcommands and the main loop
- `tests/`: end-to-end suites over temporary folders
