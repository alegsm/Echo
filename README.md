# Echo

Echo is an [MIT-licensed](LICENSE) desktop dictation app for macOS, Windows and Linux. Speak into a focused text field, then review the transcript in History. Hosted transcription uses your API key to send audio to your selected provider. The [optional Mac test build](docs/development.md#optional-local-engine-test-bundle) also supports offline Local transcription.

![An illustration of a dictation: Echo's overlay listens, shows the words as a live preview, then the sentence is pasted into the focused app.](docs/images/dictation.gif)

Hold Fn on macOS, Control+Windows on Windows or Control+Super on Linux to record. Release to finish. For hands-free recording, tap once to start, then tap again to finish. Double-tap the shortcut, also while hands-free recording runs, to repeat the latest successful transcript in History. Echo pastes it at your cursor on macOS and Windows and copies it on Linux. Settings also offers a configurable shortcut.

![Echo's History page: copy the latest transcript, keep history for 90 days, scroll, then delete one transcript after confirming.](docs/images/dashboard.gif)

The first animation is an illustration from [echostt.app](https://echostt.app). The recordings below it show Echo's dashboard with sample data.

## Install

- **macOS:** download [Echo-macos.dmg](https://github.com/alegsm/Echo/releases/latest/download/Echo-macos.dmg) from the [latest release](https://github.com/alegsm/Echo/releases/latest), open it and drag Echo to Applications. It runs on Apple Silicon Macs with macOS 13.3 or later, and it is signed with a Developer ID certificate and notarized by Apple. [SHA256SUMS.txt](https://github.com/alegsm/Echo/releases/latest/download/SHA256SUMS.txt) lists the SHA-256 of each release file. To build Echo yourself, use the [macOS source-build recipe](docs/development.md#macos-source-build).
- **Windows:** download [Echo-windows-setup.exe](https://github.com/alegsm/Echo/releases/latest/download/Echo-windows-setup.exe) from the [latest release](https://github.com/alegsm/Echo/releases/latest) and run it. It runs on Windows 10 or 11 on x64. The installer is not Authenticode-signed, so Windows SmartScreen may show "Windows protected your PC". If it does, select **More info**, then **Run anyway**. To build Echo yourself, use the [Windows source-build recipe](docs/development.md#windows-source-build).

- **Linux:** from the [latest release](https://github.com/alegsm/Echo/releases/latest), download either file. Both run on x86_64.
  - [Echo-linux-x86_64.AppImage](https://github.com/alegsm/Echo/releases/latest/download/Echo-linux-x86_64.AppImage) runs on most distributions without installing: make it executable with `chmod +x Echo-linux-x86_64.AppImage`, then start it. Keep the file where it is if you turn on **Start Echo at login**, because the login record points at it.
  - [Echo-linux-amd64.deb](https://github.com/alegsm/Echo/releases/latest/download/Echo-linux-amd64.deb) installs on Debian, Ubuntu and their derivatives with `sudo apt install ./Echo-linux-amd64.deb`. The package is named `echostt` and so is the command, so coreutils keeps `/usr/bin/echo`. If you installed a `.deb` you built yourself before, remove it first with `sudo apt remove echo`, because both packages own `/usr/bin/echostt`.

  Neither file is signed; [SHA256SUMS.txt](https://github.com/alegsm/Echo/releases/latest/download/SHA256SUMS.txt) lists the SHA-256 of each release file. X11 sessions get every feature. Wayland sessions need extra setup, as described in [Linux sessions](#linux-sessions). To build Echo yourself, use the [Linux source-build recipe](docs/development.md#linux-source-build).

All three source-build recipes include prerequisites, pinned toolchains and commands. Packaged microphone, shortcut and paste behavior still needs [physical acceptance](docs/development.md#physical-acceptance).

Runtime requirements: macOS 13.3 or later, which ships WebKit 16.4, Windows WebView2 evergreen, or x86_64 Linux with glibc 2.35 or later (Ubuntu 22.04, Debian 12 or newer). The packaged Mac app declares macOS 13.3 as its minimum, so an older macOS refuses to open it. The Linux files are built on Ubuntu 22.04, so an older glibc cannot start them; apt installs the `.deb`'s WebKitGTK and other libraries.

## Quick start

1. Open Echo's dashboard. It opens on History. When Hosted has no saved key, setup offers Permissions, then Transcription. You can keep browsing and reopen setup from Settings.
2. Grant the permissions listed in setup or Settings > Permissions. macOS needs Microphone for capture, Input Monitoring for Fn and Accessibility for automatic paste. Windows lists Microphone; use Windows Settings if access is denied or unknown. Re-check after changing OS settings. On macOS, the separate Globe tap action control can change the system Fn action and restore its previous value.
3. You can finish setup without a key. In setup, choose [an offline model](#on-this-device) or expand **Set up Hosted with a provider key** and select a provider. To choose later, open **Transcription** in the sidebar. **Next recording** shows the current destination.
   - In **Local models**, choose **Use Parakeet Q4_K_M** or **Use Parakeet Q8_0** after verification. For **Use Apple Speech**, choose an installed language on a compatible Mac.
   - In **Hosted models**, select **Add key** on a model and [set up its key](#transcription-providers). Choose **Use model** to switch. An active model with no saved key needs a key before you can record, unless you chose a [local fallback](#local-fallback).
4. Focus a text field in the app where you want the transcript. Hold the shortcut, speak and release, or tap once, speak and tap again. Echo finishes transcription and inserts the result when automatic paste is enabled. To repeat a transcript, press the shortcut twice within half a second. The first tap can briefly open the microphone. Echo cancels that recording before repeating. A double tap during hands-free recording discards all of that recording, however long it is. Stop in the overlay also finishes a recording, at once. Cancellation discards that dictation's pending result.
5. Review the final result in History. Copy is available if insertion fails or automatic paste is disabled. If a Hosted transcription piece has a transient failure, Echo retries it once, unless the recording has a [local fallback](docs/architecture.md#when-the-fallback-runs). It keeps other speech and marks any unrecovered piece with “[Transcription gap]”. The overlay reports retries and gaps during recording. If every piece fails, History keeps the gap markers for review without automatic paste or copy. Existing transcripts cannot be edited in Echo.

One quick tap that finishes hands-free recording turns the microphone off almost at once. Echo then waits until half a second after the start of that tap before it transcribes, because a second tap could still follow. A discarded recording is never pasted or saved in History. Audio that went to a provider while you spoke cannot be taken back.

Double-tap works after a restart and even with **Paste after transcription** off. Echo skips failed transcriptions and uses the saved final text, including a transcript whose original paste failed. Deleting a transcript or shortening retention can change which one comes next.

On macOS and Windows, keep the same editable field focused throughout the gesture. Echo checks the field and clipboard before sending Cmd+V or Ctrl+V. “Paste shortcut sent” means Echo dispatched the shortcut. Only the receiving app knows whether it inserted the text. If Echo can’t verify the field, use **Copy** in History. On Linux, “Copied” means the text is ready for you to paste. Turn off **Double tap to paste** or **Double tap to copy** in Settings > Paste to use two quick taps for a short recording instead. Hands-free recording then also finishes without that wait.

In the final minute before the ten-minute recording limit, the overlay shows a countdown above the orb and pulses its light red once per second. Reduced motion keeps the red light steady. The warning also applies while holding the shortcut.

In **Settings > Microphone**, choose an **Input** or select **System default** to follow your system settings. Select **Refresh** after connecting a microphone. Echo remembers your choice and applies changes to the next recording. If the saved microphone is missing, the overlay tells you when Echo uses the system default. Reconnect the microphone to use it again on the next recording. Echo never switches microphones during a recording.

Turn on **Recording sounds** in **Settings > Microphone** for short start and stop tones. Sounds start off, with **Volume** at 50%. Zero mutes both tones. Echo remembers the volume when you switch sounds off. Changes apply to the next recording.

Speak as soon as you start recording. The start tone requires a verified microphone and headphones. On Windows it also requires a selected input. Linux skips the start tone. The stop tone can play through speakers after recording ends, even if the recording was silent or too short. It doesn’t indicate transcription success. A device change or a quick restart can cut a tone short or silence it.

If the microphone disconnects during recording, open the overlay within 60 seconds. Choose **Recover to History** to finish the captured speech with the original transcription and AI Correction settings. Echo saves the result without copying or pasting it. If saving fails, open the overlay to read and select the text. **Discard**, timeout and quitting Echo end recovery. If there’s too little usable speech or Voice isolation fails, record again.

On Linux, Echo can remember USB microphones with distinct hardware serial numbers and supported built-in PCI inputs. Devices without a reliable identity appear unavailable. If the saved microphone is missing and Echo can’t identify another connected input, recording won’t start automatically on the system default. Reconnect the saved microphone and select **Refresh**, or choose **System default** to record. Choosing **System default** clears the saved preference.

On a supported Mac with Apple silicon, open **Settings > Microphone** and turn on **Voice isolation** to reduce background noise before transcription. It starts off. Echo saves your choice across launches and applies changes to the next recording. The panel shows when isolation is active. It works with Hosted, Parakeet and Apple Speech, independently of AI Correction.

Previews can take longer or wait until release. Echo can split soft sounds across pieces, miss speech or still transcribe nearby and overlapping voices. Detecting a voice at the start of a phrase doesn’t guarantee accurate words. If isolation fails, Echo stops that dictation. Retry or turn the switch off to record without filtering.

Open **AI Correction** to choose how Echo corrects text after Replacements. Local models update the preview while you speak. Hosted models correct the final text, and also your drafts while you speak if you allow **Live**. AI Correction starts **Off** on each launch. Browsing models leaves both AI Correction and **Next recording** unchanged.

Echo keeps repeated phrases when it joins pieces of a recording. If you restart a phrase after a pause, you may see it twice. AI Correction can clean up an accidental repeat.

On Apple silicon Macs, choose [ONIVO v2 by minomonchan](https://huggingface.co/minomonchan/ONIVO-speech-correction-v2-GGUF) or [S1-mini by Superwhisper](https://huggingface.co/superwhisper/s1-mini-GGUF). S1-mini runs only when dictation has an explicit English language hint. Choose Fixed English, or Automatic with an English Apple Speech locale. S1-mini skips Dynamic. Both models use [llama.cpp](https://github.com/ggml-org/llama.cpp/releases/tag/b13171).

Choose **Download** to install a model with its engine. The first download is about 547 MB for ONIVO or 502 MB for S1-mini. Echo reuses the other model’s verified engine when possible. **Cancel** keeps saved progress. **Resume** downloads the remaining bytes or verifies complete files offline. If Echo already verified an installation, go straight to **Use**.

**Use** starts one model for this session. A small recording orb appears beside **Starting ONIVO…** or **Starting S1-mini…**. It stays still with reduced motion. Choose **Cancel** to stop startup, or wait for **Active** before dictating. **Stop** keeps it selected and lets you switch. **Turn off AI Correction** clears the selection. You can download or remove the other model while one runs. Finish dictation before changing local models.

See the [ONIVO model card and license](https://huggingface.co/minomonchan/ONIVO-speech-correction-v2-GGUF), the S1-mini [LICENSE](https://huggingface.co/superwhisper/s1-mini-GGUF/blob/main/LICENSE) and [NOTICE](https://huggingface.co/superwhisper/s1-mini-GGUF/blob/main/NOTICE), and the [llama.cpp license](https://github.com/ggml-org/llama.cpp/blob/b13171/LICENSE).

For **Hosted** AI Correction, choose GPT-OSS on Groq, Haiku on Anthropic or GPT-6 Luna on OpenAI. OpenAI’s free tier can’t use GPT-6 Luna. Select **Add key** or **Manage key** to [set up its key](#transcription-providers). Each provider has one key in Echo, so Transcription and AI Correction share your Groq key and your OpenAI key.

Saving a key never turns on AI Correction. **Check key** sends one fixed test sentence to the provider and shows whether the key can use that model. The provider may charge for it. A key that works for Transcription can still be refused here. A provider can also refuse the check because of the account. Echo then keeps the last result. For some of these refusals, Echo says what may be wrong. For Groq, the account may have reached its rate limit. For Anthropic, it may have a billing problem, have reached the spending cap of its usage tier, or be sending too many requests. For OpenAI, it may be out of credit, over a spending limit, or sending too many requests. If the provider refused your Groq or OpenAI key for Transcription, check it in Transcription or replace it before you allow AI Correction. Review the 30-day sample with your own dictation count and tokens per dictation. Include the selected instructions and all billable output. With **Live**, count the input and output of every request of a dictation, not only the last one. The estimate uses the displayed rates and never reads History.

Stop any running local model first. Then choose the **Correction timing**:

- **Final only** sends the final text after you stop. Every model starts with this choice.
- **Live** also sends drafts while you speak. Each draft is your full text so far. The first can go out five seconds after the recording is confirmed, once you have said 12 words. After that, Echo sends a changed draft at most once every five seconds. Your final text goes out too, unless the last answer already covers exactly that text. Each request may cost money, even if you cancel the dictation.

Read what Echo will send, choose **Allow** (**Allow drafts and final text** for Live), then **Use**. The provider receives text after Replacements with the effective language and selected instructions, including Custom text when active. This applies even after local transcription. **Change timing** lets you choose the other timing for the model in use. The old one stays in use until you allow and use the new one. **Turn off AI Correction** stops future sends. **Revoke consent** also removes the session grant. Both work during dictation. Each activation needs fresh consent and ends when you quit Echo. Echo never falls back to another model.

Live correction is separate from Live speech. It works with every speech model, Regular or Live, hosted or on this device. With Regular speech, a draft needs a finished piece of your recording. If Echo has no words before you stop, it corrects only the final text.

Finding, replacing or removing a key ends any AI Correction permission that uses it. A key your provider rejects, or that Echo finds missing or changed, does the same. Choosing a Groq key after a comparison ends any AI Correction permission that uses a Groq key, even if you choose the same one again. The permission ends when the operation starts, so cancelling doesn’t bring it back. Choose **Allow** and **Use** again.

**Strength** applies to all five models. New and upgraded installations start on **Low**. Choose a model and expand **Exact instructions** to see the prompt, language and input format without running it.

- **Low** asks the model to preserve wording, genuine fragments and deliberate repeats. It can join false breaks, fix punctuation and remove clear hesitations and false starts.
- **Medium** also asks for grammar fixes, removal of accidental repeats and explicit self-corrections. Low does not ask the model to apply those self-corrections.
- **Custom** lets you write instructions or start from either preset. Echo keeps the language, data and output rules. The counter includes escaping for quotes, backslashes and line breaks.

Low and Medium also ask the model to replace long dashes between words with a space. Hyphens inside compound words, such as well-known, are not part of that request.

**Save** applies to future recordings. **Cancel** restores your saved settings. Echo remembers Strength and your saved Custom instructions across launches, even if you switch to a preset. When a hosted model is active, review the provider, model, key and Custom text before confirming the change. Keep secrets out of instructions.

Models can ignore these requests. ONIVO may give the same answer at every strength, even with Custom instructions. S1-mini uses a more formal style on Medium and may ignore Custom instructions.

If setup or a download is busy, wait for it to finish and save again. If Echo can’t read the saved instructions, you can still dictate. **Retry reading** checks again. A damaged entry blocks correction and saves until the data is repaired.

Here are three possible edits.

- “Um, I think, uh, we should go.” becomes “I think we should go.”
- “I want to, I want to start tomorrow.” becomes “I want to start tomorrow.”
- On Medium, “It should be three, no, actually five.” can become “It should be five.”

ONIVO and Hosted AI Correction can run without a language hint. S1-mini requires an English hint. Echo uses each accepted reply exactly as written, including spaces and line breaks. If ONIVO adds a [specific response marker](docs/architecture.md#final-ai-correction-pass), Echo keeps that phrase as it was after Replacements. The model can make mistakes, change the meaning or language, or rewrite names, numbers and identifiers. Check important details before sharing.

On Low and Medium, Echo looks for the text of each of your Replacements in a hosted correction, in the same order. The first letter may become a capital, so “the mill” may become “The mill”. If Echo does not find one of them, it drops the whole correction and keeps your text after Replacements. That can also happen when you repeat or take back a replaced word while speaking and the model removes it. If the same text also stands elsewhere in the correction, Echo can miss a changed or removed Replacement. Custom instructions and local models may still change your Replacements. Echo does not check a Replacement whose text holds a long dash, because Low and Medium ask the model to replace long dashes.

With Local AI Correction, you see speech after Replacements right away. Echo waits for 12 complete words before requesting a live correction. When more speech is ready, Echo groups about 30 to 60 words together where possible, even across short sentences. The local model receives only the current group. Echo never adds earlier groups or text from History.

With Live Hosted AI Correction, you also see your speech first. An answer replaces it in the preview only while it still matches everything you have said. New words bring your own text back until the next answer.

When you stop, Local AI Correction keeps corrections that still match the speech and gives unfinished work one second in total. A final group can be as short as four words and holds at most 384 UTF-8 bytes. Hosted AI Correction gets up to 30 seconds for each request, which holds one complete draft or dictation of up to 8,176 UTF-8 bytes, which is about 8,000 letters. Accented letters and emoji take more. In a text over 4,096 bytes, each quote or backslash counts as two bytes. Echo sets these limits itself, and a provider may still refuse a long text or need more time. Longer dictations use more of your provider account. Each correction needs at least four words containing letters and must fit the [request budget](docs/architecture.md#final-ai-correction-pass). Echo keeps the text after Replacements wherever a correction fails or gets skipped. Turning off AI Correction before saving discards its corrections.

If a transcription or AI Correction provider takes more than 10 seconds to answer, the overlay names it, for example “OpenAI servers are taking too long to respond”. Echo keeps waiting for up to 30 seconds. The message goes away as soon as the wait is over. In Live transcription both times count from the moment you stop.

When Echo pastes or copies your text without its hosted correction, the overlay can say why. **AI Correction timed out** means that the 30 seconds passed. **AI Correction skipped** means that Echo did not ask the model, for example because the text was too long or too short. The message appears after the preview and never delays your text. It disappears when you turn that model off or switch to another. Other failures appear only in the [Debug log](#privacy-and-local-data).

Echo decides when a recording starts whether AI Correction is on. With AI Correction off, a dictation waits for nothing and shows no such message. If you turn it on while you speak, it starts with the next recording.

Open **Settings → Languages** to choose how Echo handles speech and AI Correction. Changes start with the next recording. They leave your model, provider, pending retries and AI Correction activation alone.

- **Automatic** is the default. Recognition uses detection where available. Echo sends no favorites.
- **Dynamic** allows switches within a sentence. Add two to ten **Favorite languages** first. OpenAI, Deepgram and ElevenLabs Scribe v3 receive the whole list in order. Pick your **Main language** from them. Echo puts it first in the list. Only Scribe v3 uses it, and treats the others as secondary. Groq detects speech without hints.
- **Fixed** sends one language hint where supported. AI Correction explicitly names English or Spanish in its instructions. Choose the language to save it. Your previous language tag remains available in this menu. Echo keeps your favorites for later.

Parakeet always detects speech. Apple Speech always uses the exact installed locale selected in Transcription. For Apple Speech, Fixed must agree with that locale’s primary language for AI Correction to run.

For bilingual AI Correction, keep just English and Spanish as favorites and choose Dynamic. ONIVO and hosted AI Correction ask the model to preserve switches without translating. Other Dynamic sets skip AI Correction. With Apple Speech, the locale must be English or Spanish. Outside Dynamic, ONIVO and hosted AI Correction support English, Spanish or no hint.

In Settings > Transcription, set the Hosted custom prompt. **Manage models and API keys** opens the Transcription page. Settings also controls automatic paste, clipboard restoration, the double tap that repeats a saved transcript, Debug log, keeping Echo running when the dashboard closes and starting Echo at login. Phrasebook lets you add, search and remove spelling terms. Terms suggest spellings to Hosted providers. Custom prompts apply only to Groq and OpenAI.

In **Phrasebook → Replacements**, enter the text you expect to hear in **Heard as** and the exact spelling or wording in **Write**. Choose **Add rule**. Rules start enabled and stay in the order you add them. Use the switch to disable or re-enable a rule, **Edit** to change it or **Delete** to remove it. Changes apply from the next recording. Echo keeps the rules on your device and applies them to both Local and Hosted dictation.

Echo scans from left to right, ignoring case and matching whole words or phrases. The longest match at each position wins. For example, a rule for “echo studio” takes precedence over one for “echo” as soon as the second word arrives. Punctuation and spaces inside a phrase must match exactly. Echo inserts **Write** once and skips over the inserted text.

Only the changed words briefly light up in the preview. Reduced motion shows them immediately. Echo applies Replacements before local AI Correction updates the preview. When you stop, Echo applies the same rules to the final transcript. Hosted AI Correction runs then, and on Live also on drafts after Replacements while you speak. History, paste and the entry's own Copy button use the final text, even if no preview appeared.

Save up to 256 rules, including disabled rules. Both fields require text and accept up to 128 UTF-8 bytes each. Echo trims outer whitespace from **Heard as** and ignores case when checking for duplicates. **Write** keeps spaces exactly as entered.

![Echo's Phrasebook page: add a spelling term, search the list, then remove a term.](docs/images/phrasebook.gif)

By default, closing the dashboard quits Echo. To keep dictating after you close it, turn on **Keep Echo running when the dashboard closes** in Settings > Background. Closing the dashboard then hides it, and the shortcut, overlay and transcription keep working while an icon shows in the macOS menu bar or the Windows notification area. On macOS, Echo also leaves the Dock and Cmd+Tab while the dashboard is hidden, so the Dock menu cannot quit it by accident; it returns to the Dock when the dashboard opens. To bring the dashboard back, choose **Open Echo** from the icon's menu, left-click the icon on Windows, or start Echo again. To quit while it runs in the background, choose **Quit Echo** from the icon's menu. On macOS, Cmd+Q and the Dock icon's Quit work only while the dashboard is open, and they quit Echo completely. **Start Echo at login** adds a per-user login item. After you sign in, Echo then starts with the dashboard hidden if background mode is on, and with the dashboard open if it is off. The [development guide](docs/development.md#background-mode) lists what to check on a packaged build.

![Settings > Background: turn on Keep Echo running when the dashboard closes and Start Echo at login, then turn both off.](docs/images/background.gif)

When a newer release of Echo is published, a download icon button appears beside the version at the bottom of the sidebar. Echo never offers an older version or a prerelease.

- **macOS:** the button is named "Update Echo to v<version>", and while background mode is on the icon's menu adds **Update Echo**. Either one downloads the release, verifies its signature, waits until no dictation is running, installs it and restarts Echo. The button shows download progress and says when the install waits for a dictation to end; after a failure it reads "Update failed. Try again", and selecting it tries again. Nothing installs until you ask.
- **Windows:** the button is named "Download Echo v<version>", and while background mode is on the icon's menu adds **Download Echo Update**. Either one opens the [Echo releases page](https://github.com/alegsm/Echo/releases/latest) on GitHub in your browser, where you download and run the installer. Until its Windows builds are code-signed, Echo does not download or install app updates itself on Windows. If the browser cannot be opened, the button's name and tooltip change to "Could not open your browser. Download Echo v<version> from github.com/alegsm/Echo/releases", which screen readers also announce.
- **Linux:** the button and the icon's menu work as on Windows and open the [Echo releases page](https://github.com/alegsm/Echo/releases/latest) in your default browser through `xdg-open`. Download the new AppImage there and replace the old file, or install the new `.deb` with `sudo apt install ./Echo-linux-amd64.deb`, then restart Echo. Echo does not download or install app updates itself on Linux. Without `xdg-open` (from the `xdg-utils` package) the button shows the address instead.

### Linux sessions

Linux has no per-app consent for the microphone, global shortcuts or paste, so Settings > Permissions lists nothing there. Provider keys are saved in the system keyring through the Secret Service API (GNOME Keyring, KWallet or KeePassXC), which must be running and unlocked.

- **X11:** Echo watches Control+Super through XInput2 and pastes with an XTest Control+V. In terminals it sends Control+Shift+V. Nothing else is needed.
- **Wayland:** compositors hide global key state from apps and block synthetic input. To use Control+Super, add your user to the `input` group and sign in again so Echo can read `/dev/input` (read-only; it never grabs keys). That group lets every program you run read every keystroke, passwords included, not only Echo; leave it out if that trade-off is not acceptable and use the fallback shortcut. Otherwise Echo falls back to the fallback shortcut, which most Wayland compositors deliver only while an Echo window is focused. For automatic paste, install `wtype` (wlroots compositors such as Sway or Hyprland, and KDE) or `ydotool` 1.0 or newer with its daemon running (any compositor, including GNOME). Without either, the transcript is still copied, so paste it with Control+V. Wayland paste always sends Control+V, so in a terminal paste the transcript yourself with Control+Shift+V. On Wayland, Echo's own windows run through XWayland so the overlay can keep its position above other windows; set `GDK_BACKEND=wayland` to opt out.

On either session Echo does not consume Control+Super, so the focused app sees those keys too. Background mode needs a tray that supports app indicators; on GNOME that means the AppIndicator extension. Updates work as described [above](#quick-start) for Linux.

### History

Each transcript names the model that wrote it. “Fallback · Parakeet v3 Q8_0” means that a Hosted recording failed and that local model finished it. History supports Copy, individual deletion, clearing and retention changes. Delete and Clear require confirmation. Cancel or Escape leaves the records intact. Retention offers 7, 30 or 90 days and Forever; a reduction that deletes records also requires confirmation. History and settings updates synchronize across Echo's windows.

When Hosted or Local AI Correction changes a dictation, History also keeps your text from before the correction, after Replacements. Open **Before AI Correction** under the entry to read it. Its own **Copy** button copies that text. The entry's Copy, automatic paste and the double tap still use the final text. Echo keeps this copy in its local database until you delete the entry or it expires. Hosted AI Correction already sent the same text to its provider when it corrected the dictation. On Live, the provider may also have received earlier drafts, which History does not show. Delete, Clear all and the retention period remove it with the entry. Entries that AI Correction left unchanged, and entries saved by an older version of Echo, have no such control.

## Transcription providers

Setup and **Transcription > Hosted models** offer four current models. Audio is processed on the provider’s servers, and every model accepts Phrasebook terms. The model names come from [the native provider catalog](src-tauri/src/providers/mod.rs). This is the single provider catalog for the documentation.

| Provider | Model | Also uses | Provider rate |
| --- | --- | --- | --- |
| Groq | Whisper Large v3 Turbo, `whisper-large-v3-turbo` | Custom prompt | $0.04 per hour, with a 10-second minimum per request |
| OpenAI | GPT-Transcribe, `gpt-transcribe` | Custom prompt, Dynamic favorites | $0.27 per hour ($0.0045 per minute) |
| ElevenLabs | Scribe v3, `scribe_v3` | Dynamic favorites | $0.20 per hour. Key terms add 20% |
| ElevenLabs | Scribe v3 Live, `scribe_v3_live`, a [mode of Scribe v3](#scribe-v3-live) on Macs | Dynamic favorites | $0.22 per hour, billed per second. Phrasebook terms cost extra |
| Deepgram | Nova-3, `nova-3` | Dynamic favorites | $0.26 per hour in one language ($0.0043 per minute) or $0.31 multilingual ($0.0052 per minute). Key terms add $0.0013 per minute |
| Deepgram | Nova-3 Live, `nova-3-live`, a [mode of Nova-3](#nova-3-live) on Macs | Dynamic favorites | $0.29 per hour in one language ($0.0048 per minute) or $0.35 multilingual ($0.0058 per minute), billed per second. Key terms add $0.0013 per minute |

Rates are US dollars per hour of audio, read from the providers’ published prices on 2026-12-22, and for Nova-3 Live on 2026-12-26. Check your provider for current prices.

Echo sends your Phrasebook terms as key terms, or inside the prompt on Groq. When a model cannot take the whole Phrasebook, Echo leaves out terms the model can’t take and, if space runs out, keeps the newest. **Phrasebook → Terms** shows how many the selected model uses. The two token counts are estimates, because neither provider says how it counts them.

| Provider | Phrasebook terms per request |
| --- | --- |
| Groq | Terms and custom prompt share 224 tokens. A custom prompt that is too long keeps its beginning |
| OpenAI | 50 terms |
| ElevenLabs | 100 terms, each up to 50 characters and five words. Scribe v3 Live has no limit per term and takes 100 terms and 1,000 characters in total |
| Deepgram | 500 tokens, about 45 terms of ten letters, in both modes of Nova-3 |

Two models have a switch on their card in **Transcription > Hosted models**. Both switches start off, and a change applies from your next recording.

- **Keep filler words** (Scribe v3): while it is off, Scribe v3 leaves out filler words, false starts and non-speech sounds, and can drop a repeat you meant.
- **Share audio for training** (Deepgram): while it is off, every Deepgram request, **Check key** included, opts out of model training. While it is on, your requests join Deepgram’s Model Improvement Program and Deepgram keeps the audio. Turning it off cannot recall audio already shared.

### Scribe v3 Live

On a Mac, Scribe v3 can transcribe while you speak. The overlay shows the words as ElevenLabs hears them and revises them until you stop. You still get one final text, one History entry and one paste.

1. Open **Transcription > Hosted models**. On the Scribe v3 card, set **Scribe mode** to **Live**. The card shows the Live price and a notice about what is sent and billed.
2. If Scribe v3 isn’t the active model, choose **Use model**. The mode alone changes neither the model nor the source.
3. Dictate as usual. **Next recording** names ElevenLabs Scribe v3 Live.

To go back, set **Scribe mode** to **Regular**, which is also the default. Echo keeps your choice when you use another model. A change applies from your next recording, and you can’t change the mode during a dictation. **Keep filler words** applies to both modes. On Windows and Linux, Scribe v3 always works as Regular.

Scribe v3 Live sends audio to ElevenLabs as you speak. ElevenLabs bills every second, including silence. Phrasebook terms cost extra. Canceling can’t recall audio that was already sent or its cost.

Zero retention requires an ElevenLabs enterprise account. Echo doesn't request it. This holds for both modes.

### Nova-3 Live

On a Mac, Nova-3 can transcribe while you speak. The overlay shows the words as Deepgram hears them and revises them until Deepgram settles them. You still get one final text, one History entry and one paste.

1. Open **Transcription > Hosted models**. On the Nova-3 card, set **Nova-3 mode** to **Live**. The card shows the Live price and a notice about what is sent and billed.
2. If Nova-3 isn’t the active model, choose **Use model**. The mode alone changes neither the model nor the source.
3. Dictate as usual. **Next recording** names Deepgram Nova-3 Live.

To go back, set **Nova-3 mode** to **Regular**, which is also the default. Echo keeps your choice when you use another model, and the modes of Nova-3 and Scribe v3 are separate. A change applies from your next recording, and you can’t change the mode during a dictation. On Windows and Linux, Nova-3 always works as Regular.

Echo sends the audio of the whole dictation to Deepgram as you speak, silence included. Deepgram bills per second of processed audio. Phrasebook terms cost extra. Canceling can’t recall audio that was already sent or its cost.

**Share audio for training** applies to Live as well. While it is off, Echo opts each live dictation out of model training.

### Removed models

Echo no longer offers Scribe v2, xAI Grok Voice 2.0 or Mistral Voxtral Mini 3. History keeps their names. What changes depends on the Hosted model you had selected:

- **Scribe v2**: Echo now uses Scribe v3 with the same saved ElevenLabs key. The dashboard explains the move until you choose **Got it** or another model, and opens at every start until then, even if Echo normally starts hidden. You can dictate meanwhile.
- **xAI or Mistral**: Echo refuses Hosted recordings until you choose a Hosted or Local model. It opens no microphone and sends no audio. When you save that choice, Echo deletes the saved key of the model you left.
- **Local**: Local dictation keeps working. If your previous Hosted model was xAI or Mistral, choose a new one before switching to Hosted.

Any other saved xAI or Mistral key gets a notice above every page. Only its **Delete key** button removes that key. If Echo can’t delete the key or can’t confirm the deletion, it says so and keeps the button, also after a restart. On macOS, Echo can’t confirm a deletion the first time. Choose **Delete key** again: “No saved xAI key was found” means the key is gone.

If a provider refuses a request, choose another model in **Transcription > Hosted models**. Echo doesn’t switch Hosted models for you. A [local fallback](#local-fallback) can finish the dictation on your Mac.

Choose **Add key** or **Manage key** on a model in **Transcription > Hosted models** or in the hosted **AI Correction** details. You can manage any provider’s key while Local or another provider stays active. Browsing, saving, checking and removing a key leave the recording destination unchanged.

Paste a key in the password field and select **Save key**. Echo asks before saving it in macOS Keychain, Windows Credential Manager or the Linux system keyring. **Replace key** and **Remove key** also ask first. Echo can’t restore a key you replace or remove. If Echo can’t confirm a change, check access to your OS key store and try again. Your OS may refuse keys shorter than Echo’s 4,096-byte limit.

Saving sends nothing to the provider. **Check key** sends one request each time you press it. For Transcription, it sends 800 milliseconds of silent audio. For AI Correction, it sends one fixed test sentence. The microphone stays off. Provider charges may apply.

If you already have a key in the OS store, select **Find saved key** under **Add key**, then **Check key**. Find saved key can’t look for xAI or Mistral keys, so delete those before a [local reset](#delete-local-data). Echo reads saved keys when you find, save, check, compare, replace or remove one, choose **Allow**, or use Hosted transcription or Hosted AI Correction. Opening a page reads none. Saved-key indicators come from metadata. They cannot confirm that the OS item still exists or the key works. A successful check applies at that moment. Network access and account limits still apply to later dictations.

Before AI Correction can use Groq, select **Compare Groq keys** and confirm which key both features use. Echo 0.5.2 could save two, one for each feature, and Transcription keeps using its own until you choose. Echo compares them on your device and copies or deletes neither. The key you don’t choose stays in your OS key store. An Anthropic key from an older version appears after you select **Find saved key**.

### On this device

Local models run offline without a provider key in [optional Apple silicon Mac builds](docs/development.md#optional-local-engine-test-bundle). Open Setup > Transcription or Transcription > Local models. Local recognition ignores language hints, custom prompts and Phrasebook Terms. The Languages setting still applies to AI Correction. Replacements still work.

#### Apple Speech

Apple Speech needs macOS 26 or later and a build with the Apple Speech helper. Choose a language and region from **Apple Speech language**. Check the exact tag and installation status. Echo treats `en-GB` and `en-US` as different choices.

1. If the language says **Not installed**, choose **Install language** and confirm the tag. macOS may download files. If macOS reaches its reservation limit, choose an installed language. Use **Cancel installation** to stop a pending request or **Refresh** to check progress.
2. When the language says **Installed**, choose **Use Apple Speech**. Browsing and installation leave the recording destination unchanged. Check **Next recording** in Transcription.
3. Echo keeps your selection across restarts. If that exact language becomes unavailable, refresh its status, reinstall it if offered or choose another destination. Echo never switches automatically. History shows Apple Speech and the exact tag.

macOS manages language files and memory. Echo cannot remove those files or unload system memory. macOS may keep files after cancellation, switching models or deleting Echo.

#### Parakeet

NVIDIA Parakeet TDT 0.6B v3 comes in two versions. Choose **Download** on Q4_K_M (485.4 MB), Q8_0 (739.5 MB) or both. Each file downloads and verifies independently. Your current source stays selected.

After verification, choose **Use Parakeet Q4_K_M** or **Use Parakeet Q8_0** in Transcription. In Setup, choose the matching **Local** button under **Transcription source**. Both versions detect the language automatically. Changing Languages does not override detection. History and the retry overlay identify the version.

Echo checks the selected file offline after a restart. A missing or corrupt file or an unavailable engine leaves your choice in place. Echo never tries the other version or uploads the recording automatically.

The first recording loads the selected version. Only one version runs at a time. **Transcription > Local models** shows memory use in MiB on the loaded model when available. Echo frees that memory after ten idle minutes. Choose **Stop engine** to free it sooner. Stopping keeps the file, selection and pending retries. Recording again loads the model.

Open **Model details** and expand **Supported languages** for all 25 languages. **Source and license** shows the pinned file, SHA-256, [conversion notice](src-tauri/src/services/local_models/NOTICE) and [CC BY 4.0 license](src-tauri/src/services/local_models/CC-BY-4.0.txt) offline.

You can leave Transcription while either file downloads. After an interruption, use **Resume** or **Retry**. **Cancel download** stops the download and clears the partial file. **Discard** clears an idle partial file. After restarting Echo, choose **Verify** to check a complete file locally. To remove an installed or invalid file, finish dictation and switch away from that version if selected. Choose **Remove** on its card and confirm the version. Cancel or Escape keeps the file. To repair a corrupt file, download it again and select it after verification.

Before first choosing Q8_0, quit Echo and back up [the database](#locations). Restore that backup before downgrading to a build without Q8_0, even after switching to Hosted or Q4_K_M.

#### Local fallback

A local fallback finishes a dictation on your Mac when the Hosted model fails. It’s optional and separate from Local mode, so choosing one keeps your recordings on Hosted.

1. Install a [Parakeet](#parakeet) version or an [Apple Speech](#apple-speech) language in **Transcription > Local models**.
2. Open **Transcription > Hosted models**. On the active model, choose it under **Local fallback**. Your choice applies to all Hosted models from the next recording. **Next recording** shows both models.

The list offers only verified Parakeet files and installed Apple Speech languages. Choosing one downloads nothing and sends nothing. Fallback needs an Apple silicon Mac and a build with the local helpers, and Apple Speech also needs macOS 26. On an Intel Mac, Windows or Linux, the card says “Local fallback isn’t available on this device.”

Echo starts the fallback automatically when the request fails because of its key, the connection, a timeout or an unreadable reply. [Privacy and local data](#privacy-and-local-data) lists what the provider may already have. If you allowed Hosted AI Correction, it still receives the final text. Its drafts stop when the fallback starts.

If you remove the chosen model, your choice stays visible until you choose another model or **None**, and recordings have no fallback. A rejected key keeps its notice until you check or replace it. “Hosted needs attention” appears after three consecutive saved dictations used the fallback for the active model. The next saved Hosted dictation removes it. Echo keeps trying the Hosted model first.

Changing or clearing the fallback discards every pending local retry without asking.

#### Switching and recovery

Finish dictation and delivery before stopping the engine or switching models. Choose **Use model** in Hosted models or **Switch to Hosted** in Local models. **Switch to Hosted** needs no saved key. A model shows **Use model** only after you save its key, or while Hosted is active and Echo no longer offers the model you had chosen. Check the provider and model before confirming. Future recordings upload to that provider and may incur charges. Echo keeps your previous provider, language and prompt. Open **Transcription > Hosted models > Add key** to enter a key or choose **Find saved key**. Do this before recording, unless you chose a [local fallback](#local-fallback).

If Local fails, expand the overlay and choose **Retry locally** or **Dismiss** before the countdown ends. You can retry once within 60 seconds with the original recording, model, language, Replacements and AI Correction instructions on this device. Stopping the engine preserves the retry. Dismiss discards that recording. Changing the recording destination, including the Apple Speech language, discards all pending retries, even if you immediately switch back. You can cancel a pending transcription or paste in the expanded overlay. Cancellation cannot undo a completed paste.

When a Hosted recording moves to its [local fallback](docs/architecture.md#when-the-fallback-runs), the overlay removes the provider's words and shows “Using local fallback…”. Keep speaking, then finish as usual. The final text appears for four seconds with the tag “On this Mac”. The tag is never part of the pasted or copied text. If the local model fails, the overlay offers the same single local retry. “Local fallback unavailable. Check Transcription.” means that the chosen model is not ready, and that recording cannot be retried.

## Privacy and local data

- **Audio:** Rust captures and holds audio in native memory. Raw capture bytes do not pass through renderer IPC and are not saved to SQLite or diagnostic files. An interrupted recording can stay in native memory for 60 seconds. Some pieces may already have reached the selected provider. Echo pauses new requests until you choose **Recover to History**. A failed Local attempt can keep audio in native memory for up to 60 seconds for retry. Otherwise Echo discards audio after completion, failure or cancellation as active native work releases it.
- The dashboard checks available inputs without recording or requesting microphone access. Echo saves a hash of the selected device identifier in settings. Device names and identifiers stay on this computer and out of provider requests.
- Voice isolation runs on your Mac. Apple’s audio filter and the bundled Silero voice activity detector filter noise and non-voice sounds before recognition. Echo doesn’t enroll or identify speakers or blacklist dictated phrases. Hosted transcription still sends filtered speech to your selected provider. If isolation fails, Echo never substitutes unfiltered audio. Earlier requests may already have reached the provider.
- **Apple Speech:** the helper transcribes audio on this Mac. Only a confirmed installation asks macOS to reserve and download a language. Echo never falls back to a cloud speech service.
- **Parakeet downloads:** only Download, Resume or Retry for a download can contact `huggingface.co` and `us.aws.cdn.hf.co` over HTTPS. The hosts see your IP address, the requested model and any requested byte range. Echo sends no audio, transcript, API key or settings. Opening Transcription, inspecting languages and verifying a file are offline model operations.
- Local AI Correction runs offline. Only explicit Download or Resume can request weights from `huggingface.co` or `us.aws.cdn.hf.co`, and the runtime from `github.com` or `release-assets.githubusercontent.com`. These hosts see your IP address, requested file and byte range. Echo sends no audio, text, settings or credentials to them.
- Hosted AI Correction runs only after you choose **Allow** and **Use**. Each activation requires a model, a timing and consent to possible charges. **Final only** covers the final text. **Live** needs separate consent and covers full drafts while you speak as well as the final text. Groq (GPT-OSS 20B), Anthropic (Haiku 5.5) or OpenAI (GPT-6 Luna) receives the current text after Replacements with the effective language and selected instructions, including active Custom text. This includes text from local transcription. In Dynamic mode, instructions identify your English and Spanish favorites. AI Correction sends no audio, speech prompts or previous transcripts, and on Final only no drafts. A draft can hold words that you take back or that speech recognition changes later. Before you allow a model, Settings says what its provider may keep. For GPT-OSS 20B: Groq says it does not keep this text by default, but may log it for up to 30 days to fix errors or investigate abuse. For Haiku 5.5: Anthropic says it deletes this text within 30 days, but may keep it for up to 2 years to enforce its usage policy. For GPT-6 Luna: Echo asks OpenAI not to store the request. OpenAI may still keep it in abuse-monitoring logs for up to 30 days. Turning it off or canceling a dictation cannot recall a request or reverse a charge. **Check key** sends only a fixed test sentence and the English Low instructions, and turns nothing on.
- **Provider uploads:** in Hosted mode, recorded audio and the selected language, prompt and Phrasebook terms can leave the device for provider processing. Only OpenAI, Deepgram and ElevenLabs Scribe v3 receive Dynamic favorites for recognition. Every Deepgram request asks Deepgram to keep the audio out of model training, unless you turn on **Share audio for training**. Some chunks upload while recording continues. With [Scribe v3 Live](#scribe-v3-live) or [Nova-3 Live](#nova-3-live), Echo sends the whole recording to ElevenLabs or Deepgram over one connection while you speak, silence included. Cancellation suppresses results but cannot recall a request already sent. Provider retention and account policies apply. Zero retention requires an ElevenLabs enterprise account. Echo doesn't request it.
- **Local fallback:** while you have [one chosen](#local-fallback), Echo sends each part of a Hosted recording to the provider at most once. After any failure it neither retries that part nor sends the whole recording. If the request fails because of its key, the connection, a timeout or an unreadable reply, Echo sends nothing more to the provider for that recording, and the chosen local model transcribes all of it on this computer. Other failures do not start the local model. The provider may charge for audio it already received. Hosted AI Correction can still receive the final text if you allowed it. Silence, cancellation and microphone problems never start the fallback. If the local model fails, Echo keeps the audio in native memory for up to 60 seconds for one retry.
- **Renderer text:** the webviews receive transcript text and metadata. The overlay can show partial text during recording. Ordinary transcripts reach History and clipboard delivery. Recovered transcripts go to History only.
- **Credentials:** keys entered in dashboard drafts pass to native code for OS credential storage. Capture and transcription responses do not return saved keys to the renderer. Keys are not stored in SQLite or logs.
- **SQLite:** the local database stores plaintext transcript text, the text from before AI Correction when a correction changed it, replacement rules, settings including favorites, prompts, AI Correction strength and Custom instructions, language, provider/model, recording metadata, timings and delivery outcomes. It stores no recorded audio or API keys.
- **Clipboard:** automatic delivery and double-tap both request exclusion from OS history and clipboard managers. Third-party managers may ignore those markers. Restoration preserves text only, so images and files are not restored. Both **Copy** buttons of a History entry use ordinary clipboard behavior, so clipboard managers can record that text. See [delivery mechanics and limits](docs/architecture.md#transcript-delivery).
- **Update checks:** packaged Echo asks `https://echostt.app/update/latest.json` and, when that has no answer, `https://github.com/alegsm/Echo/releases/latest/download/latest.json` whether a newer release exists, at launch and once a day. The request carries no account, settings, transcript, key or Echo version, but like any web request it shows your IP address and the time to those hosts and to GitHub's download host. On macOS, an install downloads the release from GitHub. On Windows and Linux, the download button opens `https://github.com/alegsm/Echo/releases/latest` in your browser and Echo makes no further update request.
- **Diagnostics:** In Settings > Debug log, turn on **Detailed logging** before dictating if AI Correction leaves text unchanged. It’s off by default. The log shows how long AI Correction took and whether it returned changed or unchanged text, skipped a pass, timed out or failed. For Hosted AI Correction it names the model and why a correction failed, for example a rejected key, a rate limit or a reply cut off at the length limit. It also records cancellations and revoked access. The architecture reference [lists the reasons](docs/architecture.md#ai-correction-diagnostics) for GPT-6 Luna and the other Hosted models. Echo can still cancel delivery after AI Correction returns. Settings shows the log path.
- Detailed logging also records capture events and aggregate signal statistics. Echo records warnings and crash locations even with the switch off. Logs stay local unless you share them. They exclude audio, transcripts, proposed edits, replacement rules, prompts, credentials, clipboard contents, raw provider bodies and device names or IDs.

### Locations

| Data | macOS | Windows | Linux |
| --- | --- | --- | --- |
| Database | `~/Library/Application Support/app.echostt.desktop/echo.sqlite3` | `%LOCALAPPDATA%\app.echostt.desktop\echo.sqlite3` | `~/.local/share/app.echostt.desktop/echo.sqlite3` |
| Logs | `~/Library/Logs/app.echostt.desktop/` | `%LOCALAPPDATA%\app.echostt.desktop\logs\` | `~/.local/share/app.echostt.desktop/logs/` |
| Start Echo at login | `~/Library/LaunchAgents/Echo.plist` | `Echo` value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` | `~/.config/autostart/Echo.desktop` |

Parakeet files live in the `models` folder beside `echo.sqlite3`. Installed files are `parakeet-tdt-0.6b-v3-Q4_K_M.gguf` and `parakeet-tdt-0.6b-v3-Q8_0.gguf`. Each partial download has the corresponding name with `.part` appended.

On Apple silicon Macs, `polish/` beside `echo.sqlite3` holds ONIVO in `installed/` and S1-mini in `installed-s1/`. Each has its own runtime. They need about 564 MB and 519 MB respectively, or 1.08 GB together. Allow space for the remaining download plus the installation. Running a model needs another private copy of that installation. Resumable files live in `partial-onivo/` and `partial-s1/`.

The log directory contains `Echo.log`, `Echo.1.log` and `Echo.2.log`. [Echo](src-tauri/src/bounded_log.rs) keeps up to 1 MiB in each file, 3 MiB total. Entries expire within 14 days. Echo may remove entries up to a minute early when several expire together, or sooner if space runs out. Echo cleans up while running, including when idle. If you quit Echo, it removes expired entries at the next launch. Entries without a readable timestamp are discarded.

The login record holds only the path to Echo and the `--launched-at-login` argument, never transcripts, settings or secrets. Turning **Start Echo at login** off removes it. On Windows it also removes the Task Manager startup switch for Echo under `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run`.

### Delete local data

For ordinary history cleanup, use History's Delete, Clear or retention controls. They also remove the text from before AI Correction. Settings and provider credentials remain. SQLite overwrites deleted transcript content from this version onward and attempts to truncate the write-ahead log. If cleanup remains pending because the database is busy, a later purge or launch attempts it again.

To remove diagnostic files, turn off Debug log, quit Echo, then delete `Echo.log`, `Echo.1.log` and `Echo.2.log` from the log directory above. This does not clear History, settings or credentials.

For a full local reset, remove any Parakeet model or partial download in Transcription > Local models. macOS controls Apple Speech files separately. If Parakeet is active and you have no saved keys, choose **Switch to Hosted** there before removing Parakeet. If model storage was unavailable, check the models folder after quitting Echo. Remove only the model files you recognize.

Older builds ignore saved AI Correction preferences and your choice of Groq key. Downgrading leaves Custom instructions on disk and cannot recall text already sent to a provider.

To remove the Anthropic key, open Haiku in **AI Correction**, choose **Manage key**, then **Remove key**. Echo removes only the Groq key you use now. If you had two, remove the other yourself in Keychain Access on macOS, Credential Manager on Windows or your keyring app on Linux. The Transcription key is service `app.echostt.desktop` with account `groq-whisper-turbo`. The AI Correction key is service `app.echostt.desktop.polish` with account `polish-groq`. Windows joins them into one name, such as `polish-groq.app.echostt.desktop.polish`.

To remove a local AI Correction model or partial download, turn off AI Correction if that model is selected. Choose **Remove** for the model and confirm. Echo keeps your original imports. See [recovery](docs/architecture.md#local-ai-correction) for damaged or unrecognized files.

Turn off **Start Echo at login** in Settings > Background, restore any Fn preference changed through Echo on macOS and remove saved provider keys through Transcription > Hosted models > Manage key > Remove key. Confirm each removal. If Echo can’t confirm that a key is gone, it keeps the key listed. Choose **Remove key** again or check your OS key store. Quit Echo, then delete `echo.sqlite3` and any adjacent `echo.sqlite3-wal` and `echo.sqlite3-shm` files from the data directory above. Remove the three log files separately. Deleting the Echo app on macOS does not remove the login record, so turn the switch off before you delete or uninstall Echo on either OS. This resets local History, settings and replacement rules; removing the database alone does not remove OS credentials. Keys left in the OS store for current models can be reused through **Find saved key** after the reset, so remove them in Hosted models first if you don't want that. If Echo shows an **Unused xAI key** or **Unused Mistral key** notice, choose **Delete key** there before the reset.

After a reset, Echo can’t see or delete an xAI or Mistral key left in the OS store. Remove it yourself in Keychain Access on macOS, Credential Manager on Windows or your keyring app on Linux. Look for service `app.echostt.desktop` with account `xai-stt` or `mistral-voxtral-3`. Windows joins them into one name, such as `xai-stt.app.echostt.desktop`. Leave the other `app.echostt.desktop` items alone unless you want to remove those keys too.

Deletion does not retroactively compact free pages left by older versions, erase backups, or erase data already sent to providers or copied by other apps. [Storage mechanics](docs/architecture.md#storage) explain these limits.

## Contribute

Start with [CONTRIBUTING](CONTRIBUTING.md), then use the canonical [development guide](docs/development.md) and [architecture reference](docs/architecture.md). Report security issues through [SECURITY](SECURITY.md).

Bundled fonts have [source and license records](static/fonts/SOURCES.md). Artwork maintenance lives in [the brand guide](design/brand/README.md).
