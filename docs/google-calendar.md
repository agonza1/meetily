# Google Calendar recording titles on macOS

During macOS onboarding, or later in **Settings → Recordings → Google Calendar**, click **Connect Google Calendar** and approve read-only access at Google in your browser. Meetily starts with titles from your primary calendar. You can change the selection or turn off **Use calendar titles** at any time. Primary, secondary, and shared calendars with event-read access can be selected. Google consent is broader than the selection: Meetily uses read-only scopes and fetches events only on the selected calendars. Disconnect clears the local connection and attempts to revoke Google's grant; if offline, you can also remove access in your Google Account.

Meetily refreshes a small in-memory event window in the background. When the title is missing at recording start, Meetily checks the original start time again in the background and can apply a match when saving. Recording never waits for Google. An ambiguous match leaves the usual title in place. Calendar titles are local and protected from summary-generated titles, just like manual edits. Calendar never starts or stops recording.

If macOS blocks access to the saved credential after a local rebuild, use **Restore Calendar access** to approve it in Keychain. Meetily requests Google consent again if its grant has expired or been revoked. Reconnecting the same account keeps its calendar selections.

## Build and acceptance

Provision a **Desktop app** OAuth client for this fork in Google Cloud with the Calendar API enabled. Configure the consent audience and grant the synthetic test account access (add it to Test users for an external project in Testing). Request only `calendar.calendarlist.readonly` and `calendar.events.readonly`. Set `MEETILY_GOOGLE_CALENDAR_CLIENT_ID` in the build environment. If the provisioned Desktop client requires the companion client value in the token request, set `MEETILY_GOOGLE_CALENDAR_CLIENT_SECRET` there as well; a Desktop client is public, and its client value must not be treated as a confidential server credential. Never commit Google credential files, refresh credentials, or access tokens. Builds without a client ID cannot connect. Complete applicable Google verification before public distribution.

Use the same bundle identifier, OAuth client, and stable Apple code-signing identity across upgrades. Ad hoc signatures can require renewed access to an existing Keychain item after each rebuild. Google OAuth projects with an external audience in Testing issue Calendar refresh tokens that expire after seven days.

For Mac packages built with GitHub Actions, set the client ID as a repository Actions variable and the optional companion value as an Actions secret with the same names. Maintainers configure the client once for the fork’s builds. Each user approves access for their own account through Google.

On the signed arm64 candidate, have the authorized tester connect a synthetic account with its primary calendar and a separate shared test calendar. Select both, check recurring and shifted invitations, one title for duplicates, and timestamp fallback for overlaps, no grant, and offline with an expired window. Verify the names via normal and menu-bar starts, save, rename, and regenerate a summary. Check that Disconnect removes both selections and the credential, prevents new Calendar titles, and allows a new Connect. Report bundle signing, live consent and hardware acceptance separately.


## Optional credential helper for local macOS builds

A local fork can keep Calendar access across app rebuilds using the same installed helper executable on macOS 12 or later. The user-scoped launch agent starts on demand and exits when idle. Both processes check the other process's code signature. Only Calendar operations cross XPC, and only the helper reads the long-lived Google refresh credential.

Build Meetily and the helper with the same existing local Desktop OAuth client and set `MEETILY_CALENDAR_HELPER_CERT_SHA1` to the SHA-1 fingerprint of your dedicated local signing certificate. Build the helper using `cargo build --locked -p meetily --features calendar-credential-helper --bin meetily-calendar-credential-helper`. Sign the helper with identifier `com.meetily.transcript-qa.calendar-credentials` and the local Meetily app with the existing `com.meetily.transcript-qa` identifier. Keep the app and helper on the same local certificate. Restrict the private signing key to approved signing operations. A binary signed with that key and the Meetily app identifier is trusted by the helper. The installer reads the public certificate from `~/Library/Application Support/Meetily Local Build/meetily-local-signing.pem`.

Run `python3 scripts/macos/install-calendar-credential-helper.py /path/to/the/signed/helper` from the signed-in user's account. Regular local app builds reuse the helper already installed. In the app, choose **Restore Calendar access** to grant the helper one-time access to the saved Google credential. **Disconnect** clears both the helper's credential and any remaining legacy credential. Google can still require fresh consent when it expires or revokes its grant.

Before adopting the helper locally, verify that two separately rebuilt app versions can use the same installed helper, an unrelated binary cannot access it, and Disconnect removes the credentials. Test one scheduled Calendar event through a real recording and save. Builds without the local certificate configuration continue using the regular Keychain integration.
