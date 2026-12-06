# Replica

Replica keeps files in sync between folders on one Mac. You describe each sync as a job in the config file. A job has two or more sides, such as `source` and `dest`, with a folder or a file for each side. Its flow sets the allowed directions for each kind of change: edits, new files, and deletions. Replica watches the folders and copies each change as it happens. Before it overwrites or deletes a file, it saves the old version in an archive. A dashboard in your browser shows what replica is doing.


## Example

```yaml
state: ~/scripts/replica/live
dashboard: { port: 18516 }

jobs:
    mylibrary:
        sides:
            source: ~/Desktop/mylibrary/
            dest: ~/scripts/desktop-library/
        flow: "source <-> dest [edit create]"
        resolve: "source newer dest"

    skills:
        sides:
            source: ~/scripts/skills/{name}.md
            dest: ~/.claude/skills/{name}/SKILL.md
        flow: "source -> dest [all]"
```

The `mylibrary` job keeps two folders in sync in both directions. Edits and new files travel either way. If you delete a file on one side, replica restores it from the other side. When both sides change the same file, the newer version wins.

The `skills` job copies each `skills/NAME.md` to `NAME/SKILL.md` in one direction, including deletions. If you edit a copy on the `dest` side, replica puts back the version from `source`.

[config.example.yaml](config.example.yaml) covers the other settings:

- variables and profiles
- split sides, with a separate location for each project folder
- ignore lists
- read-only mode
- shell commands to run after a sync
- commands to transform content on its way from one side to another

[docs/design.md](docs/design.md) explains how replica decides what to do with each file.


## How to Run

Install replica with Cargo from the repository folder:

```sh
cargo install --path .
```

Cargo puts the `replica` command in `~/.cargo/bin`, a folder on your PATH.

Replica reads its config from `~/.config/replica/config.yaml`. Create that folder and copy the example config into it:

```sh
mkdir -p ~/.config/replica
```

```sh
cp config.example.yaml ~/.config/replica/config.yaml
```

In the copy, change the paths to your own folders. Then check it for mistakes:

```sh
replica check
```

Once the check passes, start replica:

```sh
replica start
```

`replica start` registers replica with launchd, the macOS service manager. From then on, launchd starts replica at each login and restarts it after a crash. `replica stop` stops replica. Replica stays stopped through later logins until the next `replica start`.

Replica reads the config only when it starts. After you edit the config, run `replica check` again, then `replica restart`.

`replica status` shows whether replica is running and what each job is doing. The dashboard at http://localhost:18516 shows the same information in more detail. `replica --help` lists the other commands.

Replica writes its own log to `logs/daemon.err` in the state folder. Each event and error gets a line there with the local time. A job with a `log` setting also writes its events to its own log file.


## Safety

Before replica overwrites or deletes a file, it copies the old file into an archive in the state folder. Each job has a history page on the dashboard, where you can download old versions.

Replica writes each file to a temporary file first and then renames it into place. After a crash, the folder holds either the complete old file or the complete new one.

If a folder with synced files disappears, for example when you unmount a drive, replica treats the folder as unavailable. The job waits until the folder comes back, with its records unchanged.

Before you move or rename synced folders by hand, run `replica pause`. Run `replica resume` when the folders are in their new places and the config matches them.

In read-only mode, replica checks the folders and shows its planned changes on the dashboard. It leaves the files as they are. When you try a new config, start in read-only mode. You can set `read_only: true` in the config before `replica start`, or run `replica read-only on` while replica runs. After the planned changes on the dashboard look right, run `replica read-only off` to let replica write. The switch at the top of the dashboard does the same.

You can also make a single job read-only. Put `read_only: true` under that job, or give its name to the command, as in `replica read-only on mylibrary`.
