/**
 * What an agent wrote, painted as text: its line breaks and its `code`, and nothing else. An agent
 * reads what anybody put in the repository, so a link or an image of its own could take the reader,
 * or what they are reading, somewhere else.
 */
export function PlainText({ text }: { text: string }) {
  // Between a pair of backticks is code: every other piece.
  return text.split(/`([^`\n]+)`/).map((piece, at) =>
    // biome-ignore lint/suspicious/noArrayIndexKey: a text has no other name for its pieces
    at % 2 === 1 ? <code key={at}>{piece}</code> : piece,
  );
}
