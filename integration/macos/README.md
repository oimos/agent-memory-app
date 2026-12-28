# macOS LaunchAgent template

`dev.ccmem.maintenance.plist.template` is generated from `ccmem scheduler install --dry-run`
(`plutil -lint` passes). It runs `ccmem --quiet maintenance` at 00/03/06/09/12/15/18/21 local time plus at load,
as a user LaunchAgent with `ProcessType=Background`, `LowPriorityIO`, `Nice=10`. It is not resident:
each run syncs enrolled projects and exits. Model jobs never run unless explicitly enabled and budgeted.

Recommended (review first):

```bash
ccmem scheduler install --dry-run        # shows the plist and launchctl steps; changes nothing
ccmem scheduler install --no-load        # writes ~/Library/LaunchAgents/dev.ccmem.maintenance.plist only
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.ccmem.maintenance.plist
launchctl print gui/$(id -u)/dev.ccmem.maintenance
```

Removal: `ccmem scheduler uninstall` (or `launchctl bootout gui/$(id -u)/dev.ccmem.maintenance`
and delete the plist). Data is not deleted.
Automated tests use a fake `launchctl`; a real LaunchAgent was NOT installed during development.
