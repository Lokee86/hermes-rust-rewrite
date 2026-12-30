# Run your first chat

[Mercury documentation](INDEX.md) · [简体中文](first-chat.zh-CN.md) · [繁體中文](first-chat.zh-TW.md)

## Try the optional guide

Choose **Start guide** on the Welcome screen to walk through asking a question or attaching a file. Send a real prompt at any point. Guide replies stay in their own panel and never become chat messages. **Skip guide** hides the panel and saves your place. Open Welcome from the command palette and choose **Resume guide** to continue, or **Replay guide** after finishing.

Keyboard users can open Welcome from the command palette. Press **G** to start or resume. Reopen Welcome during the guide to choose **A** or **B** for a displayed reply, or **S** to skip. These keys work only inside Welcome.

The Desktop `onboarding-guide` feature includes the stock plugin. It starts off for each profile. The plugin stores the current step in `plugin-data/onboarding/progress.json`. Builds without this feature retain normal setup and chat creation.

## Choose your language

Choose **简体中文**, **繁體中文** or **English** on the welcome screen or under **Settings → Appearance → Interface language**. Changes take effect immediately. The choice stays in the current library’s `appearance-preferences.json`. **System default** follows `MERCURY_LANGUAGE` at startup, then the operating system. Use `zh-Hans` for Simplified Chinese, `zh-Hant` for Traditional Chinese or `en` for English. A saved explicit choice takes priority. Without a script, Chinese locales in Taiwan, Hong Kong and Macao select Traditional Chinese. Other Chinese locales select Simplified Chinese. Other languages fall back to English.

On the welcome screen, use Left and Right to change the language, then press Enter to continue. Use Left and Right to switch between light, dark and system appearance. Press Backspace to return or Enter to finish. Esc closes an open custom color picker first, then the guide. On the returning user’s guide, keys 1 through 5 open the numbered destinations.

Use your usual input method. While a candidate is being composed, Enter chooses the candidate and does not submit the message or a settings field, command, wake phrase, pet description or Quick Entry capture. If Chinese characters appear as boxes, install a Chinese font such as Noto Sans CJK SC or TC and restart Mercury. To find commands, search the command palette in Chinese or English. Type `/压缩` or `/壓縮` in the composer to find `/compress`, then select the command. Command names, API fields, file paths and your saved conversations stay unchanged. Model replies depend on the model. You can request a specific script in your message.

The interface language does not select a model region or change where your messages go. Check your provider’s endpoint and region before sending. Some service errors, extension content and operating system dialogs may appear in their original language. The interface language applies to Desktop and the gateway CLI and terminal; the browser workspace and third-party plugin pages keep the language their page ships with.

## Connect a provider and send a message

1. Download the package for your platform from [Mercury downloads](../README.md#downloads), or follow [Build from source](../README.md#build-from-source). Open Mercury. On the welcome screen choose **Make it yours** to continue.
2. Use the settings gear to open **Providers**. Choose **Accounts** to connect a supported account, **API keys** to save a key for a provider, or **Custom Endpoints** to supply an endpoint URL, model, and its key. Save changes before sending a chat.

   On **Custom Endpoints**, start from **Empty form** or from a local server's preset (Ollama, LM Studio, llama.cpp or vLLM), which fills in that server's default address. Enter the base URL, which usually ends in `/v1`, and the key. A server on this computer or your local network may need no key; a hosted endpoint does. **Test connection** asks the endpoint for its models and reports how many it lists or why it failed, **Choose model** picks one of them, and **Save** stores the endpoint. Testing and choosing change only the form: nothing is stored, and the model your chats use does not change, until you choose **Save**. If you leave the page without saving, the form is discarded and your chats keep using the provider they had. A saved row shows **In use**, **Key saved** or **No key**, and **Remove** deletes it.
3. Choose **New session** in the sidebar, select the connected model from the model picker, and send a simple prompt such as **Say hello in one sentence**. A successful send shows your message followed by a streamed reply. If an installed gateway plugin redirects a sent message to another conversation, Mercury switches to that conversation, shows a brief notice, and closes an untouched empty draft tab.
4. Open the chat again from the sidebar. A stock gateway can return the unfinished reply alongside its saved transcript. While a turn is running, the chat shows its saved tool rounds and continues the live reply after the latest correction.

A Nous Portal sign-in belongs to the profile that opened it. If that profile signs out or another sign-in replaces its account while the code is pending, start sign-in again. A normal credential refresh for the same account does not cancel the code.

Long chats open at the latest exchange. Select **Show earlier messages** at the top to read back through the chat. **Show newer messages** moves forward a page and **Jump to latest** returns to the live reply. The window keeps a small section on screen while the full conversation stays saved.

You can choose a different model or reasoning effort during a reply for your next message. While the model picker is open, Mercury batches incoming text behind it to keep the menu responsive. Closing the picker restores the usual update rate. Live voice stays immediate.

Opening the model picker puts the keyboard in its search field, so you can type to filter the list straight away.

The model picker keeps the list it last showed. Opening it draws that list immediately and, once the list is five minutes old, asks the selected provider once for a newer one without moving the current model, the search text or the keyboard focus. A gateway that reports a changed catalog (`model_catalog.changed`) makes an open picker re-read its list in place and marks a closed picker's list stale so the next open refreshes it; automatic refreshes leave the remote provider and route alone. An explicit refresh only sends a changed route, and saving a provider record the gateway already has announces nothing. A failed refresh keeps the cached rows, waits five minutes before the next open tries again, and the **Refresh** control asks again immediately. Mercury only asks the desktop's own provider connection, so opening the picker never dials a gateway or wakes another machine.

![Mercury welcome screen on Windows](../assets/docs/first-launch.png)

![An example prompt and reply above the desktop composer](../assets/docs/first-chat.png)

If there is no usable model, check the connected provider under **Settings → Providers** and select one of its models in the chat picker. If the UI cannot attach to a local profile or a reply was interrupted, see [local runtime and recovery](local-runtime.md#recover-a-chat-without-resending). For an isolated test of a code change, the [contributor guide](../CONTRIBUTING.md#run-your-first-test) has a local test that uses a temporary catalog.

If Mercury confirms the selected local model accepts only text, an image stays in your draft and the app asks you to choose an image-capable model or remove the image. Local profiles with configured fallback providers can still attempt the turn.

Open **Context usage** in the status bar to see the estimated size of the conversation. **Your messages** includes expanded file references and attached text or images. Once earlier turns are summarized, their files count toward the summary only through the summary text.

A chat that runs on your saved ChatGPT sign-in also shows a **Plan allowance** there. It is the plan's own limit and is separate from the size of the conversation. Mercury checks it when you open the panel. If ChatGPT limits a turn or a background task in this chat, the panel warns you even if a fallback answered. Use **Refresh** to check the allowance. A rate limit alone cannot tell you how much of the plan remains. If a check fails, the allowance is shown as unavailable, because it is unknown and not used up. A limit stays on screen until a later check of the same account confirms it has lifted. **Review fallback models** opens the model settings and changes nothing by itself. A chat on another gateway uses that gateway's sign-in, so its allowance is not shown.

If ChatGPT reports a limit and both the five-hour and weekly windows are full, check each reset time. When either is missing, the panel shows **Reset time unavailable** and still shows any known times. Select **Refresh** to check again.

In the Chats sidebar, expand **Cron jobs** and choose a routine to see its five most recent runs. Each routine shows its own history.

From the floating HUD, opening **Keyboard Shortcuts** or another settings page brings the main window forward. The chat model picker opens inside the HUD.

A link to `mercury://launch` opens Mercury or brings its main window forward. It preserves the current chat and draft and ignores any path or query on the link. When another window changes the usage-sharing choice for this profile, returning to this window refreshes the consent prompt and Settings.

To switch local profiles, select another profile under **Agents** and choose **Open in its window**. Your unsent text, attached files and any pending tool approval stay in the original chat. Return to that window to approve the tool or send the draft.

Drag across text in a prompt, reply paragraph, heading, code block or displayed tool output. Press `Ctrl+C` (`Cmd+C` on macOS) to copy just that selection. A selection stays within one block. To copy the full message, right-click the message and choose **Copy**.

## Open a Hermes Cloud chat

Open **Settings → Gateways → Hermes Cloud**. Choose **Account**, sign in, select a cloud agent, and choose **Connect**. If Mercury prompts for certificate trust, check the gateway and certificate before accepting.

The **Agents** section of the chat sidebar lists profiles on the connected cloud gateway. Select a profile to see its chats. Every profile on that gateway uses the same dashboard sign-in, and a chat opens with the history saved under its selected profile.

## Sign in to a remote gateway with the browser

In **Settings → Gateways → Remote**, enter the full gateway address, including its mount path such as `/mercury`. Choose **Sign in with browser** to open its sign-in page. If the browser offers a `mercury://gateway-sign-in?…` link, copy it into **Paste Mercury browser sign-in link**. Compare the code with the one in the browser before choosing **Codes match — approve browser sign-in**.

Approval uses the Google sign-in Mercury saved for the exact gateway address in the link. If the panel reports a missing sign-in, enter that full address in **Remote URL**, sign in there, then paste the link again. The **Remote URL** field controls which gateway the desktop connects to.

## Use OpenCode Go

**Settings → Providers → Accounts → OpenCode Go** (or **API keys → OpenCode Go**) opens the OpenCode Go key form; saving a key for `https://opencode.ai/inference/go`, then **Discover models** lists the models that key can use. Mercury also accepts the older `https://opencode.ai/zen/go/v1` URL, but the documented `/inference/go` base is the preferred and verified route.

OpenCode Go requires a stable `x-opencode-session` on every inference request; Mercury derives one from the conversation and sends it with Bearer auth and a `Mercury/<version>` user agent. The catalog also lists decision and embedding models; Mercury's chat picker shows only `chat` models. Each model names a native protocol (`chat-completions`, `responses`, or `messages`) and Mercury routes to that protocol, falling back to Chat Completions when the catalog names an unsupported one such as `interactions`. Picker rows show the native protocol. The Model page also shows the rolling, weekly, and monthly Go usage meters from `/v1/usage`. A dash means the provider did not report a usable value. If no window reports usage or status, refresh to retry.

When a model whose native API is Responses or Messages has to use the Chat Completions fallback, OpenCode translates the request and response. Tool calls keep the same Mercury contract, but protocol-specific features from the native wire may not be available on the fallback route. Mercury saves the selected native route — protocol, catalog base URL, reasoning field, and supported efforts — with the saved endpoint and the remote gateway's provider record. Sessions created without desktop options, conversation compaction, one-shot requests, and plugin structured inference all use that route, so they do not silently switch to Chat Completions. Remote gateway sessions keep the same route after a restart.

OpenCode Go entitlement failures are reported as-is: a rejected key, a workspace without Go, or a model outside the plan stops the turn instead of retrying another provider.

## Use Command Code

**Settings → Providers → Accounts → Command Code** (or **API keys → Command Code**) opens the Command Code key form. Model discovery reads `https://api.commandcode.ai/provider/v1/models`, which is public, so **Discover models** works before a key is entered; saving a key is still required to chat. Each model advertises `supported_endpoints` (`/chat/completions`, `/responses`, `/messages`) and Mercury picks the matching native route — Responses for `gpt-*`, Messages for `claude-*`, Chat Completions otherwise — and saves it with the endpoint. Command Code authenticates with `Authorization: Bearer` on every route, including the Anthropic Messages wire, so it never sends `x-api-key`.

**Zero Data Retention** is a labeled switch on the Command Code provider page, **on by default** for a new endpoint. When on, Mercury sends `x-cmd-zdr: 1` on every inference, compaction, plugin-structured, and delegated request, so only upstreams that store nothing and never train on your prompts serve them. Some models cost more under ZDR, and a model with no ZDR-capable upstream **refuses** the request with `422 cmd_zdr_no_providers`; Mercury shows that message naming the model, with a link to the ZDR docs, instead of silently downgrading. Turn the switch off for that model, or pick another. ZDR also only allows client-executed `function` tools, which is what Mercury sends.

Command Code publishes no usage or balance API, so the Go-style meters are not shown; billing and usage live in Command Code Studio (`https://commandcode.ai/studio`). A `403 upgrade_required` is surfaced with that link.

## See your Nous Portal billing

Sign in to Nous Portal and open **Settings → Billing** to read the balance, spending cap and other details your role can see. **Usage** in the sidebar and `/usage` open the same page. Mercury reads the details when you choose **Refresh billing details**. The page has no purchase or payment action. **Manage billing in Nous Portal** opens your browser.

If Portal cannot answer, or returns an unreadable amount or billing switch, the page says the balance is unknown. A reported zero balance and an explicitly disabled setting remain visible. An account or role without billing access gets its own message, and so does a sign-in that Portal no longer accepts. Reopening Settings on Billing checks the current sign-in before showing a balance. A reply for a previous sign-in is discarded.

Under **Settings → Providers → Accounts**, turn off **Show Portal billing and free-tier offers** to hide this page, `/subscription`, `/topup`, the one-time offer and the sidebar sign-in prompt for this profile. Mercury stops requesting balances and **Usage** opens model settings. You can still sign in under **Accounts**, set up providers and chat.

Desktop includes the `portal-billing` feature by default. Builds without it omit the switch and behave like a profile with billing turned off.

## Find your chats

To bring chats over from Hermes, open **Import sessions**, choose your `state.db` and select **Read history**. Use **Import all** or search and choose **Import matching**. See [Switch from Hermes](migrate-to-mercury.md) for the local chat command and what gets copied.

Choose **Search chats** in the sidebar and type part of a chat title. Local search also matches session IDs and updates immediately. To search saved message text, use the native gateway’s [`session.search`](../crates/gateway/README.md#search-saved-session-history). On a hosted gateway, Mercury waits for a brief pause in typing and combines matching pages without repeating a chat. Select **Search chats** again to close the box and restore the list for your current archive filter.

The sidebar keeps pinned chats in their own **Pinned** section above your agents; select **Pinned** to fold it away. Under **Agents**, the open agent's card lists its chats. Select the card to fold or show them; the fold stays with that agent. While you search, matches show even in a folded section, and the folds return when the search clears. Use **⋯** beside **Agents** to manage agents. A green dot marks the chat you have open, and each row shows how long ago it changed, with **Now** for the last minute.

When a remote machine is connected, choose **All connected machines** in the sidebar. This shows active chats on this device and up to 1,000 recent chats per connected gateway. Search by title, machine or profile. Each row shows its machine and profile, even if both machines call their profile `default`. Select a row to switch to its machine and open the chat.

**Refresh** updates the combined list. If a machine is unavailable, use **Retry** beside it while the other chats remain usable. **Stop** appears beside the running chat on its own machine. Choose **Back to this machine** to leave the combined view.

## Reuse a prompt in another local chat

In builds with the [optional prompt history plugin](../crates/gateway/README.md#owner-prompt-history), open **Settings → Chat** and turn on **Suggest sent prompts**. This is off by default, including after a named profile import. **Personality** is still available independently.

If the gateway cannot load suggestions, **Retry** in **Settings → Chat** checks the same connection again. It reads history without resending any prompt.

Type the start of a prompt you sent from the composer. **Use suggestion** fills in the draft. Review it and press **Send** when ready. **Dismiss** hides that suggestion until you edit the draft. These controls leave normal typing and input method shortcuts alone.

This setting stores eligible prompts in a **plaintext** history file inside the current local profile. Other clients using that same file can read them. Mercury skips credential-shaped text, but a filter cannot recognize every sensitive message. Turn the setting off to clear suggestions and stop reads and writes. Existing history remains on disk. To erase it, turn the setting off, close other clients sharing the file and remove `.hermes_history` in that profile. This leaves the chat transcripts intact.

## Branch into a different project

In an idle local chat, send `/branch Other project` with the destination project's name or ID. Use `/branch` without a name to inherit the current workspace. The original chat keeps its transcript and folder.

In the child, `/rewind 2` previews keeping the first two turns. Check the number of turns that will be removed before sending `/rewind confirm`. A changed chat needs a fresh preview. After reopening Desktop, select the saved terminal tab to reconnect in the branch workspace. If that terminal has expired, choose **New terminal** to replace its bookmark and start a new shell.

A paste goes only to the terminal connection where you requested it. If another tab, workspace or connection is active when the clipboard responds, Mercury drops the paste. Check the active terminal before pasting again.

## Check which build a machine runs

**Settings → About** lists this app's own build first, then every saved machine once, each with the version that machine reported for itself. A gateway is asked only while Mercury already holds a connection to it (for an SSH machine, only while its own tunnel is the one connected), so a machine that is asleep, offline or not connected reads **Version unknown** instead of being woken up to answer; connect to it, or choose **Check again**, to replace that with its version. A version that was never checked is never shown as up to date. Mercury updates only itself from this page — a gateway is updated on the machine it runs on.

## Follow a local routine result

In **Routines → Inbox**, select a result. When new results arrive, refreshing the local Inbox keeps the selected result open while it remains in history. **Open result chat** opens the conversation for that run. **Routine chat** takes you back to its source. **Show run** selects the run that delivered this result, even if the routine has run again. After switching profiles or choosing another result, use the links on the newly selected item.

## Follow a remote routine result

With a remote profile connected, open **Routines** to view that profile's Inbox. Select a result to mark it read. **Show run** looks up its run ID. **Open result chat** and **Routine chat** follow the result and source conversations on that gateway. **Load older results** expands the list. Use **Refresh** to pick up reads on another device or retry after reconnecting.

An unavailable or unsupported remote Inbox displays an error. Named profiles on a shared stock gateway cannot open Inbox because its requests lack a profile selector. Switch back to the local profile for local routines.

## Follow what a tool did

A reply's tool calls fold into one line above it, such as **Read system clock and 2 more steps**. Select the line to see each call and its result. A run with a failed or refused call starts open and says how many failed or did not run; select the line to fold it like any other.

![A turn whose three tool calls fold into one summary line, opened to show each call and its result](../assets/docs/tool-run.png)

## Respond to a tool approval

Choose **Manual**, **Smart**, or **Off** in **Settings → Safety → Approval mode** to set the local profile’s tool approval policy.

When a turn reaches a tool requiring approval, Mercury shows **Approval required** in the transcript. Read the tool name and arguments, then choose **Allow once** or **Deny**. If the connection drops while the card is open, reopen the same chat to recover its pending request. Use [the recovery guide](local-runtime.md#recover-a-chat-without-resending) if the active outcome is uncertain after a restart.

![The pending approval card showing tool details with Deny and Allow once buttons](../assets/docs/tool-approval.png)

## Use a screen reader

In the main Desktop window, use your reader's text navigation to review the visible conversation. Mercury exposes the focused message editor, the command and model search fields, and the selected command. Opening the command palette hides the covered conversation from the reader. Press Escape to return to chat.

Press **Ctrl+K** (**Command+K** on macOS) and search for **Attach file**. Review the displayed tool and arguments before searching for **Allow once** or **Deny** when a single request is pending. In provider settings use Tab and Shift+Tab to move between fields. The API key field reports focus without its contents.

This read-only view uses the existing keyboard commands. Floating windows, embedded web previews and optional plugin controls need separate checks. Live reader verification is tracked in [#298](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/298).

## Use the keyboard

| Task | Windows and Linux | macOS |
| --- | --- | --- |
| Send from the focused composer | Enter | Return |
| Insert a newline | Shift+Enter | Shift+Return |
| Queue a message while a turn runs | Ctrl+Enter | Command+Return |
| Send now, replacing the running reply (attachments included) | Alt+Enter | Option+Return |
| Allow the single pending tool call | Ctrl+Alt+Enter | Command+Option+Return |
| Deny the single pending tool call | Ctrl+Alt+Backspace | Command+Option+Delete |
| Open a new session | Ctrl+N | Command+N |
| Open the model picker | Ctrl+Shift+M | Command+Shift+M |
| Open the command palette | Ctrl+K or Ctrl+P | Command+K or Command+P |
| Zoom in | Ctrl+= | Command+= |
| Zoom out | Ctrl+- | Command+- |
| Reset zoom | Ctrl+0 | Command+0 |

To attach a file from a chat, open the command palette, type **Attach file**, and press Enter. Choose a file in the system dialog or press Esc to cancel. Your draft stays in the composer.

When a single **Approval required** card appears, read the tool and its arguments. Choose **Allow once** or **Deny**, press Ctrl+Alt+Enter or Command+Option+Return to allow, or press Ctrl+Alt+Backspace or Command+Option+Delete to deny. The shortcuts act only on the single pending card in the selected chat; if several cards are pending, use the buttons on each card. You can also open the command palette and type the full action name, **Deny** or **Allow once**. Check the tool name beside the highlighted action and press Enter. Esc leaves the request pending. After a reconnect or a change of request, reopen the palette to review the current card.

On a settings page, press Tab to move to the next text field and Shift+Tab to go back. The page scrolls to keep the field in view, and moving past the last field returns to the first. Fields you cannot edit while a reply is running are skipped. Buttons, switches and menus are not part of this order yet.

In the palette, type **Routines** or **Star map** and press Enter to open that page. **Library** and **Artifacts** find the same page in either layout. You can also search for **Cron jobs** to open Routines.

When the terminal pane is open beside chat, click the pane you want to type in. A focused terminal also accepts text committed by an input method.

To send a separate prompt while keeping an unfinished draft, open **Quick Entry**, choose **Current chat**, and send. The draft text and its attachments stay in the main composer. Keys typed in Quick Entry stay in Quick Entry: its close chord dismisses it instead of closing a chat in the main window, and main-window shortcuts do not run behind it.

Zoom in, Zoom out and Reset zoom change **Settings → Appearance → UI Scale** by one offered step and stop at both ends. On a keyboard where `+` shares the `=` key, Ctrl+Shift+= and Command+Shift+= also zoom in. These shortcuts keep working while the composer has focus.

Open **Settings → Keyboard Shortcuts** to view or customize the available bindings. A keyboard layout or an existing custom binding can change what the app displays.

![The Keyboard Shortcuts settings page with bindings grouped by task](../assets/docs/keyboard-shortcuts.png)

## Work with project files

In the composer, use the reference picker to include a file’s contents or a folder’s directory listing in your message. You can also browse into a directory to select a file. The picker quotes paths containing spaces so the complete name reaches the gateway.

You can leave **Library** (called **Artifacts** in the other layout) open while a local reply finishes. New files from that turn appear automatically. To inspect a file, select it in the list. If you were already reading another file, its preview stays open.

If the scan fails or the current chat can't be read, Desktop retries once. If a file is still missing, check that the chat and its files are available, then choose **Refresh**. When a reply rewrites an image you're viewing in Library, the viewer reloads the image and keeps your zoom.

If a file has both staged and unstaged edits, open **Review**, select the file, and use **Staged** or **Unstaged** to inspect each change.

## Check a messaging connection

Open **Connections → Messaging**. **Catalog package only** marks Feishu/Lark, Weixin and QQ Bot. **Unsupported Labs integration** marks DingTalk, WeCom and Yuanbao. These entries show migration guidance and have no credential form or Enable action. If you used one in a previous profile, [review the connection before switching](local-runtime.md#review-imported-messaging-settings).

Select Feishu/Lark, Weixin or QQ Bot to check the package in this profile. The result distinguishes a missing package from an installed package that is disabled or needs review. Even an enabled package leaves messaging inactive. After making changes in **Capabilities › Plugins**, choose **Check package again**. The check reads local files without installing anything or contacting the service.

## Find webhook subscriptions

Open **Connections → Webhooks** to see the profile’s subscriptions or create a new one. Choose the route's pinned signature scheme (**Generic V2** by default, or **GitHub**, **GitLab**, or **Linear**) and use **Rotate secret** whenever you replace a sender's signing key. Choose **Messaging** on the same page to return to the messaging connections.

## Voice

On Windows and Linux, Mercury provides [local Rust dictation and a personalized wake phrase](native-voice.md).

## Move and resize the window on Linux

On Linux the window has no desktop title bar. Use the Minimize, Maximize and Close buttons at its top right. Drag an empty part of the header or of a side rail to move the window, and double-click there to maximize or restore it. Drag any edge or corner to resize it. On a touchscreen, drag an empty part of a side rail or of the header once with a finger, or touch an edge of the window, to bring back the desktop's title bar and edges, then move and resize the window by those. The row of chat tabs scrolls instead.

## KDE Plasma on Wayland

Right-click the composer to paste, or select text and right-click to copy or cut. Opening the menu keeps the composer’s selection.

On Plasma Wayland the composer uses direct keyboard input when no input method is configured. Set `MERCURY_WAYLAND_IME=1` before launching Mercury to enable native composition, or `MERCURY_WAYLAND_IME=0` to use direct input if Backspace or symbols stop working.

Mercury draws with the GPU and uses its software renderer only when no GPU renderer starts. If the window flickers or fails to draw, set `ICED_BACKEND=tiny-skia` before launch to select the software renderer.
