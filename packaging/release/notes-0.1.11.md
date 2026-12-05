# FROG 0.1.11

This release is mostly security hardening, from a review of everything FROG reads from the server and from messages.

## Security

- A message built to be deeply nested could crash FROG. Its structure is now read only to a safe depth, and the rest of the message still syncs.
- Saved attachments and exports are marked as downloaded from the internet. On Windows, SmartScreen and Office's Protected View apply to them; on macOS, Gatekeeper does.
- The attachment warning now covers web pages and images that open in a browser (HTML, SVG, MHT), the most common phishing attachments, plus more installer, shortcut and script types.
- The impersonation warning catches an address anywhere in the sender's name, such as "PayPal (support@paypal.com)", not only a name that is just an address.
- Sender names and subjects always show on one line. A subject can no longer add a line that looks like a different sender, in the reader, the list or a notification.
- Links written in punycode (`xn--…`) are checked for lookalike letters like any other international name.
- The SPF, DKIM and DMARC badges trust only the verdict Gmail wrote when it received the message. If it isn't there, they show "not reported" rather than a pass a sender could have forged.
- "Waiting for reply" lists only mail Gmail labelled as sent, so a message with your address forged in it doesn't appear there.
- A very long message no longer freezes the window. The reader shows the first 3,000 lines, and View original or Save has all of it.
- One message the server describes in a way FROG can't read is skipped, instead of stopping the whole sync.
- Other hardening against a misbehaving server: mailbox names that would break a command are refused, very large message numbers no longer use a lot of memory or stop the background worker.

## Changes

- Status messages appear in a bar at the bottom of the window. Connection, cache and update states stay there while they apply, and clear by themselves. Errors stay until you dismiss them. Hover the bar to see every message that's showing.
- Restart and Restart to update moved to the bottom bar, beside the message.

## Downloads

- **Linux (x86_64):** `frog.AppImage`. Installed copies of 0.1.0 and later update themselves to this version.
- **macOS (universal):** `FROG-macos-universal.zip`. Not yet signed with a Developer ID, so macOS asks you to approve it on first open. Move the app to Applications first.
- **Windows (x86_64):** `frog.exe`. Not yet code-signed. Automatic updates on Windows wait for signing.
