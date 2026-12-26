import { describe, expect, it } from "vitest";
import casesJson from "../../../../crates/testkit/data/session_model_words.json";
import type { SessionView, StandInView } from "../../protocol/generated";
import { answerAuthor, sessionModelWords } from "./sessionModel";

type Pick = Parameters<typeof sessionModelWords>[0] & { case: string; lines: string[] };
interface Answers {
  case: string;
  written_by: Array<StandInView | null>;
  words: Array<string | null>;
}
const cases = casesJson as { beside_the_pick: Pick[]; on_answers: Answers[] };

// Reached by: `crates/testkit/data/session_model_words.json`, `crates/render/src/session_model.rs`
describe("the model of a session in words", () => {
  it.each(cases.beside_the_pick)("beside the pick: $case", (session) => {
    const { pick, others } = sessionModelWords(session satisfies Partial<SessionView>);
    expect([pick, ...others]).toEqual(session.lines);
  });

  it.each(cases.on_answers)("on answers: $case", ({ written_by, words }) => {
    const said = written_by.map((author, at) => {
      if (!author) return null;
      const { name, why } = answerAuthor(author, written_by[at - 1]);
      return name + why;
    });
    expect(said).toEqual(words);
  });
});
