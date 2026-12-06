# To do

## Open questions

- Should `changed` actions also run when read-only mode blocks a change? A notification could then say that changes are waiting.
- Guard against mass deletion: when a sync plans to delete more than some fraction of a job's files, put the job in read-only mode until someone turns writing back on. Replica already treats a missing folder as unavailable. That check handles an unmounted drive. If someone empties a mounted drive by mistake, the check lets the deletions through.
- When replica finds a conflict at a location and skips the change there, it still updates the record at the change's original location. Should that record keep its old value until someone settles the conflict? The conflict stays open in both cases, since the other locations still disagree.

## Mechanisms

- Let a split variable take values from a list in the config as well as from folders on disk. A listed folder could then appear as a missing location before anyone creates it.
- Get the list of existing files from the directory listing, in place of calling stat for each key. If you rename a file on a case-insensitive volume and change only its letter case, replica then sees a deletion plus a new file. With stat, it sees two files with the same inode.
- Delete the records of a location after it has been gone from both the config and the disk for a long time.
- Keep the file's last hash in its deletion record. A merge command can then use that content as its base.
- Add a merge resolver. With `a merge b`, replica runs a three-way merge command on the two versions of a file. The base comes from the last record, including a deletion record.
- Skip `.git`, `node_modules`, and similar folders by default when splitting a side. The example config leaves them out with a `[a-z]*` constraint.

## Interface

- Make `replica status` list the waiting and blocked keys of each job.
- Build a menu bar app to poll `/status.json` and post to the control routes.
- Port replica to Windows:
    - accept forward slashes in patterns
    - use Task Scheduler or the `windows-service` crate in place of launchd
    - add a tray app
