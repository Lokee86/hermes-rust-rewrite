# Switch from Hermes Agent to Mercury

[Mercury documentation](INDEX.md)

## Purpose

Try Mercury with a chat you already have, without replacing your Hermes installation or profile.

## Overview

Mercury can copy one chat, a set of search results or every conversation in a Hermes history database. The installed command line also offers a reviewed whole-profile import. The original stays unchanged. New messages in either app won’t show up in the other.

## Try it alongside Hermes

1. [Download the latest stable Mercury release](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/latest). On macOS, use the DMG to install `Mercury.app` beside `Hermes.app`; the legacy ZIP uses the old app name.
2. Finish any active Hermes turn. In Mercury’s local desktop, open **Import sessions** from the sidebar. Choose the original `state.db` from the Hermes profile you want to copy, then select **Read history**. The default is usually `~/.hermes/state.db` on macOS and Linux or `%LOCALAPPDATA%/hermes/state.db` on Windows. Named and custom profiles have their own [Hermes home](https://github.com/NousResearch/hermes-agent/blob/main/website/docs/developer-guide/session-storage.md).
3. Choose a Mercury project first if you want to attach the copies to it. Select **Import all** for the entire list. With a search active, **Import matching** copies every match, even beyond the first 150 shown. For one conversation, select **Import** beside it, review any warnings and select **Open imported chat**.
4. [Connect a provider](first-chat.md#connect-a-provider-and-send-a-message) before sending a new message. Check the copied conversation and the selected workspace first.

## Review a whole profile in Desktop

Use **Import sessions** in a local Desktop profile. For history alone, stay on the session picker and choose a `state.db` file. For projects, supported attachments, notes and skills, choose **Bring a whole profile…**. Older builds with only the history picker can still copy conversations.

1. Finish active turns and back up the destination. Close Hermes and other writers to both profiles. Keep both folders unchanged until the copy finishes. Choose the Hermes profile folder containing `state.db` or `config.yaml`. You can paste its path and press Enter to review.
2. Check the source and destination paths, skipped files and sign-ins. Review every page. For a missing project folder, choose a replacement workspace and select **Review profile** again. Without a replacement, the affected chat can be imported without a project.
3. **Cancel** returns to the history picker without applying the plan. Choose **Import reviewed profile** to copy. After completion, open an imported chat and check the project, files and history. Review skills before accepting them, check paused routines and reconnect accounts separately.

After an error, correct the problem and review the same source and mappings again. Use **Resume reviewed import** after a failed copy. If the app closed, reopen the original local destination, select the same source and mappings and review again. The importer reuses existing projects and chats. A changed source or destination requires another review. See [recovery and rollback](local-runtime.md#recover-a-whole-profile-import) before restoring a backup.

## Import all sessions from chat or the command line

Import into a local profile. Settings disables both single and bulk imports while connected to a remote gateway. If you switch away during a copy, it finishes in the original local profile. Switch back to see those chats.

In a local desktop chat, send `import all sessions from ~/.hermes/state.db` as a message by itself. Use the full path to your own file or a path starting with `~/`. Mercury opens the import panel and copies the conversations locally. The command works without a provider and keeps the path out of the model request.

Mercury expands `~/` using your operating system’s home directory. If it cannot find that directory, supply the full path.

An agent with local shell access can run `mercury gateway import-sessions --all "/path/to/state.db" --json`. See the [standalone CLI and destination options](../crates/gateway/README.md#import-local-session-history).

Check the totals for new, previously imported and failed conversations. A failed copy leaves the successful copies in place. After fixing the problem, read the file again and retry. Mercury keeps your existing copies and their edits.

## What the desktop copies

| Item | What to expect |
| --- | --- |
| Chat history | Text and recorded tool history. Imported tool records do not carry approvals or rerun tools. |
| Attachments | The session picker does not restore attachments into the chat. Review the source archive if you need to inspect the original data. |
| Profiles and connections | The session picker does not move projects, persona, memory notes, skills, routines, provider settings or credentials. Choose your Mercury project and reconnect your accounts separately. |

## Bring a whole profile from the command line

Use the installed [whole-profile CLI](../crates/gateway/README.md#import-a-reviewed-hermes-profile)
for supported projects, attachments, persona, memory, preferences, skills and
routines. Keep Hermes closed, preview into a new review file, and inspect its
source, destination, item dispositions and workspace mappings. Apply with that
file's review ID and the same explicit destination. Preview again when the source
or a mapping changes. The desktop's **Import sessions** button continues to copy
history only.

Imported skills need review, routines stay paused and messaging connections and
provider accounts need normal review and sign-in. Retry the same unchanged plan
and source folder after an interrupted import; completed copies and destination
edits remain. Keep the original profile until you have checked your chats,
attachments and workspaces. Integration authors can use the same
[library preview and importer](../crates/library/README.md#preview-a-whole-hermes-profile).

## Related docs

- [Desktop history import and its limits](../crates/library/README.md#manual-hermes-import)
- [Whole-profile recovery and rollback](local-runtime.md#recover-a-whole-profile-import)
- [Feature parity and compatibility limits](../FEATURE_PARITY.md)

## Notes

Keep the original Hermes profile. If you go back to Hermes after trying Mercury, any new Mercury turns stay in Mercury.
