# Native Claude paste envelopes

These two user-record shapes retain a real Claude transcript's native paste
wrapper bytes: two leading newlines, the hexadecimal id, matching closing tag,
and final newline. The person text, routing header, paths, and all other payload
words were replaced entirely with neutral synthetic text. No original user words
or record metadata are included. The second payload models an agent message.

The byte-zero, typed-prefix and typed-suffix cases reproduce additional observed
record shapes with synthetic bodies. Expected text files remove matched transport tags and their envelope formatting:
one LF after the opening tag and before the closing tag, the leading blank line
when the block starts the message, and the final LF when it ends the message.
Every other byte stays intact.
