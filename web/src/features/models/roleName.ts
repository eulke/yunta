/// Profile names and role names share the engine's identifier length limit.
const NAME_CHARS = 48;

/** Feedback as a person types. The action stays unavailable until the name is nonempty. */
export function roleNameProblem(raw: string): string | null {
  const name = raw.trim();
  if (!name) return null;
  if (!/^[a-z0-9-]+$/.test(name)) return "Use lowercase letters, numbers and hyphens.";
  if (name.length > NAME_CHARS) return `Must be at most ${NAME_CHARS} characters.`;
  return /^[a-z]/.test(name) ? null : "Must start with a lowercase ASCII letter.";
}
