# EvolveApp 2.4.33 (DRAFT, not published; John's go needed)

- The X button now quits EvolveApp completely (EVO-BUG-21122). Unread numbers and notifications stop while the app is closed. Tray Quit and Cmd+Q unchanged.
- Coming in 2.4.34: Settings choice (quit or keep in tray), first-time note, start at sign-in.

## Known release-tag fault (found 4 Dec 2026)
The publish step tags `v<version>` on the default branch head (master, 4b4c4e3 = 2.4.29), not on the release branch it built. So:
- `v2.4.30` and `v2.4.32` point at 4b4c4e3, not at their code. Real code: 2.4.30 = 50013ac, 2.4.31 = f385a57 (never published), 2.4.32 = d4790d9 (4d09114 adds only the CI test workflow).
- The published binaries and the update feed are unaffected (they come from the build run, not the tag).
- 2.4.33 would get the same wrong tag unless release/2.4.33 is merged to master first or the tag is set by hand after publishing.
Fix (needs approval, tags not moved by this tab): merge release/2.4.33 (it contains 2.4.30 to 2.4.32) into master, then force-move v2.4.30 to 50013ac and v2.4.32 to d4790d9 (git tag -f, push --force on the two tags; the GitHub releases stay as they are).
