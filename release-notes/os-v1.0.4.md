Claude Code chats can now read Gmail fully: when Google asks before it hands over an email, the question shows in Claude Code's own terminal.

### Fixed

- **Claude Code chats couldn't read mail from outside your organisation**: Google asks before it hands such an email
  over, and Claude Code couldn't show Google's question, so it answered "cancel" without a word and the agent said
  the read was declined. Marv now serves Gmail, Google Calendar and Google Drive to Claude Code itself, through the
  login Marv already has, and passes Google's question on in a form Claude Code shows: "MCP server "gmail" requests
  your input", with Google's choices (Allow once, Always allow this tool, Don't allow). "Don't allow" is chosen to
  start with, and Esc counts as no. Where Claude Code can't ask, the question is Marv's "gmail asks" card instead.
- **No second Google sign-in in Claude Code**: an app Marv is signed in to works in Claude Code chats as it is. An app
  Marv isn't signed in to is still Claude Code's own, as before (`/mcp` › Authenticate).

### Known issues

- **macOS and Windows builds aren't signed yet**, so each asks once before the first open.

### Feedback

Please report anything that breaks, feels slow or confuses you in the
[issues](https://github.com/Flologix/marv-os/issues).
