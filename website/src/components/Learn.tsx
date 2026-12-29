import { useCallback, useEffect, useRef, useState } from "react";
import type { KeyboardEvent, ReactNode } from "react";
import { LessonEngine } from "../lib/lessonEngine";
import { LESSONS, missed, schemasIn } from "../lib/lessons";
import type { Lesson as LessonData } from "../lib/lessons";
import type { Answer, Loading, Stopped } from "../lib/owl";
import { Sculpture, Valley } from "./Depth";
import { AnswerCard, PlayHud } from "./Playground";
import { Footer, InkFilters } from "./Sections";

/** `code`, **bold** and *italic* in a line of prose. */
function inline(text: string): ReactNode[] {
  return text.split(/(`[^`]+`|\*\*[^*]+\*\*|\*[^*\s][^*]*\*)/).map((part, i) => {
    if (part.startsWith("`")) return <code key={i}>{part.slice(1, -1)}</code>;
    if (part.startsWith("**")) return <b key={i}>{part.slice(2, -2)}</b>;
    if (part.startsWith("*") && part.length > 2) return <em key={i}>{part.slice(1, -1)}</em>;
    return part;
  });
}

/** Paragraphs are separated by a blank line; a line break inside one is kept. */
function Prose({ text }: { text: string }) {
  return (
    <>
      {text.split(/\n\n+/).map((paragraph, i) => (
        <p key={i}>
          {paragraph.split("\n").map((line, j) => (
            <span key={j}>
              {j > 0 && <br />}
              {inline(line)}
            </span>
          ))}
        </p>
      ))}
    </>
  );
}

export function LearnIndex() {
  return (
    <>
      <InkFilters />
      <PlayHud />
      <main id="top">
        <section className="hero play-hero">
          <Valley />
          <Sculpture of="book" />
          <h1 className="cut">
            <span className="cut-line l1">Learn one</span>
            <span className="cut-line l2">idea at a time.</span>
          </h1>
          <p className="lede">
            Short lessons on the parts of OQL worth knowing. Each one runs the real engine in your tab,
            <br className="wide" /> so you read a line, change it, and see what it does.
          </p>
        </section>
        <section className="band" id="lessons">
          <div className="wrap">
            <ol className="learn-list">
              {LESSONS.map((lesson, i) => (
                <li key={lesson.slug}>
                  <a href={`/learn/${lesson.slug}`}>
                    <b className="learn-no">{String(i + 1).padStart(2, "0")}</b>
                    <span className="learn-title">{lesson.title}</span>
                    <span className="learn-blurb">{lesson.blurb}</span>
                    <span className="learn-meta">
                      {lesson.steps.length} steps · {lesson.minutes} min
                    </span>
                  </a>
                </li>
              ))}
            </ol>
          </div>
        </section>
      </main>
      <Footer home="/" />
    </>
  );
}

/** A value in a table of rows: a nested object or a list is shown as it is written. */
const show = (value: unknown) =>
  value === null || value === undefined ? "null" : typeof value === "object" ? JSON.stringify(value) : String(value);

const fetched = ({ got, of }: Loading) =>
  of > got ? `${(got / 1048576).toFixed(1)} of ${(of / 1048576).toFixed(1)} MB` : `${(got / 1048576).toFixed(1)} MB`;

export function LessonPage({ lesson }: { lesson: LessonData }) {
  const engine = useRef<LessonEngine | null>(null);
  const box = useRef<HTMLTextAreaElement>(null);
  const [awake, setAwake] = useState(false);
  const [loading, setLoading] = useState<Loading | null>(null);
  const [stopped, setStopped] = useState<Stopped | null>(null);
  const [failed, setFailed] = useState("");
  const [alive, setAlive] = useState(false);
  const [at, setAt] = useState(0);
  const [codes, setCodes] = useState<string[]>(() => lesson.steps.map((step) => step.code));
  const [answer, setAnswer] = useState<Answer | null>(null);
  const [run, setRun] = useState(0);
  const [busy, setBusy] = useState(false);
  const [difference, setDifference] = useState<string | null>(null);
  const [done, setDone] = useState<boolean[]>(() => lesson.steps.map(() => false));
  const [hint, setHint] = useState(false);
  const [solution, setSolution] = useState(false);
  const [tables, setTables] = useState<Record<string, Answer>>({});

  const step = lesson.steps[at];
  const code = codes[at];
  // The collections of the step's database and of what is in the editor, the later one winning.
  const shapes = [...new Map(schemasIn(lesson.setup + "\n" + (step.setup ?? "") + "\n" + code).map((shape) => [shape.name, shape])).values()];

  // Every step begins from the lesson's own database, so what an earlier step wrote is not there.
  const begin = useCallback(
    async (index: number) => {
      if (!engine.current) return;
      setBusy(true);
      const setup = lesson.setup + "\n" + (lesson.steps[index].setup ?? "");
      const made = await engine.current.reset(setup);
      // What the step starts from, to show beside it.
      const shown: Record<string, Answer> = {};
      for (const { name } of schemasIn(setup)) shown[name] = await engine.current.run(name);
      setTables(shown);
      setBusy(false);
      if (made.errors.length) setFailed(`The lesson's own data did not load: ${made.errors[0]}`);
    },
    [lesson],
  );

  useEffect(() => {
    setAlive(true);
    const owl = new LessonEngine();
    engine.current = owl;
    owl.onLoading = setLoading;
    owl.onStopped = setStopped;
    owl.onFailure = setFailed;
    owl.onReady = () => setAwake(true);
    void begin(0);
    return () => {
      owl.close();
      engine.current = null;
    };
  }, [begin]);

  const go = (index: number) => {
    setAt(index);
    setAnswer(null);
    setDifference(null);
    setHint(false);
    setSolution(false);
    void begin(index);
    document.getElementById("lesson-top")?.scrollIntoView({ behavior: "smooth", block: "start" });
  };

  const ask = async () => {
    if (!engine.current || busy) return;
    setBusy(true);
    // Each try starts over, so a step that inserts rows gives the same answer however often it runs.
    await engine.current.reset(lesson.setup + "\n" + (step.setup ?? ""));
    const gave = await engine.current.run(code);
    // The data as the code left it, so what the reader wrote shows up in the panel.
    const after: Record<string, Answer> = {};
    for (const { name } of shapes) {
      const rows = await engine.current.run(name);
      if (!rows.errors.length) after[name] = rows;
    }
    setTables(after);
    setBusy(false);
    setAnswer(gave);
    setRun((n) => n + 1);
    if (gave.errors.length) {
      setDifference(null);
      return;
    }
    const why = missed(step.goal, gave);
    setDifference(why);
    if (!why) setDone((was) => was.map((one, i) => one || i === at));
  };

  const keys = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if ((event.metaKey || event.ctrlKey) && event.key === "Enter") {
      event.preventDefault();
      void ask();
    } else if (event.key === "Tab" && !event.shiftKey) {
      event.preventDefault();
      const field = event.currentTarget;
      const { selectionStart: from, selectionEnd: to, value } = field;
      setCodes((was) => was.map((one, i) => (i === at ? value.slice(0, from) + "  " + value.slice(to) : one)));
      requestAnimationFrame(() => field.setSelectionRange(from + 2, from + 2));
    }
  };

  const edit = (value: string) => setCodes((was) => was.map((one, i) => (i === at ? value : one)));
  const solved = done[at];
  const last = at === lesson.steps.length - 1;
  const nextLesson = LESSONS.find((other) => other.slug === lesson.next);

  return (
    <>
      <InkFilters />
      <PlayHud />
      <main id="top">
        <section className="hero play-hero learn-hero">
          <Valley />
          <p className="learn-kicker">
            <a href="/learn">Learn</a> · {lesson.minutes} minutes
          </p>
          <h1 className="cut">
            <span className="cut-line l1">{lesson.title}</span>
          </h1>
          <p className="lede">{inline(lesson.idea)}</p>
        </section>

        <section className="band play-band" id="lesson-top">
          <div className="wrap">
            <div className="tour-rail" role="tablist" aria-label="Steps of this lesson">
              {lesson.steps.map((one, i) => (
                <button key={one.title} role="tab" aria-selected={at === i} onClick={() => go(i)} disabled={busy}>
                  <b>{done[i] ? "✓" : String(i + 1).padStart(2, "0")}</b>
                  {inline(one.title)}
                </button>
              ))}
            </div>

            {shapes.length > 0 && (
            <div className="learn-data" aria-label="The data this step works on">
              <p className="learn-data-title">The data</p>
              <div className="learn-data-cards">
                {shapes.map((shape) => {
                  const got = tables[shape.name];
                  const columns = got ? [...shape.fields.filter((f) => got.columns.includes(f)), ...got.columns.filter((c) => !shape.fields.includes(c))] : [];
                  return (
                    <div className="learn-data-card" key={shape.name}>
                      <pre className="learn-schema">{shape.text}</pre>
                      {!got ? (
                        <p className="learn-norows">No rows yet. Run it to add them.</p>
                      ) : (
                        <div className="learn-rows">
                          <table>
                            <thead>
                              <tr>
                                {columns.map((c) => (
                                  <th key={c}>{c}</th>
                                ))}
                              </tr>
                            </thead>
                            <tbody>
                              {got.rows.map((row, i) => (
                                <tr key={i}>
                                  {columns.map((c) => (
                                    <td key={c}>{show(row[c])}</td>
                                  ))}
                                </tr>
                              ))}
                            </tbody>
                          </table>
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            </div>
            )}

            <div className="learn-grid">
              <div className="learn-say">
                <h2>{inline(step.title)}</h2>
                <Prose text={step.say} />
                {step.task && (
                  <p className="learn-task">
                    <b>Your turn.</b> {inline(step.task)}
                  </p>
                )}
              </div>

              <div className="learn-do">
                <div className="code-card form-code play-code">
                  <span className="form-tag">OQL</span>
                  <textarea
                    ref={box}
                    value={code}
                    onChange={(event) => edit(event.target.value)}
                    onKeyDown={keys}
                    spellCheck={false}
                    autoCapitalize="off"
                    autoCorrect="off"
                    aria-label="OQL to run"
                    rows={Math.max(5, code.split("\n").length + 1)}
                  />
                  <div className="play-bar">
                    <button className="run strong" onClick={ask} disabled={busy || !!failed || !!stopped || !awake}>
                      {stopped || failed ? "Run" : !awake ? "Waking" : busy ? "Running" : "Run"}
                    </button>
                    <button className="learn-quiet" onClick={() => edit(step.code)} disabled={busy || code === step.code}>
                      Start again
                    </button>
                    <span className="play-hint">
                      <kbd>⌘</kbd>
                      <kbd>↵</kbd>
                    </span>
                  </div>
                </div>

                <div className="bench-answer">
                  {stopped ? (
                    <div className="verdict refused play-verdict">
                      <span className="stamp-mark">Asleep</span>
                      <p>
                        The engine could not be {stopped.stage === "fetch" ? "fetched" : "started"}: {stopped.why}. Nothing is wrong
                        with your browser; a slow or broken connection does this.
                      </p>
                    </div>
                  ) : failed ? (
                    <div className="verdict refused play-verdict">
                      <span className="stamp-mark">Asleep</span>
                      <p>{failed}</p>
                    </div>
                  ) : !awake && loading ? (
                    <div className="verdict waiting play-verdict" role="status">
                      <p>{loading.got < loading.of ? `Fetching the engine: ${fetched(loading)}.` : "The engine is here, and waking up."}</p>
                      <div className="fetch-bar" aria-hidden="true">
                        <i style={{ width: `${loading.of ? Math.min(100, (loading.got / loading.of) * 100) : 0}%` }} />
                      </div>
                    </div>
                  ) : awake && !answer ? (
                    <div className="verdict waiting play-verdict" role="status">
                      <p>The engine is ready. Press Run to see what this gives.</p>
                    </div>
                  ) : (
                    <AnswerCard answer={answer} run={run} alive={alive} />
                  )}
                </div>

                {answer && !answer.errors.length && difference && (
                  <p className="learn-close" role="status">
                    <b>Not quite.</b> {difference}
                  </p>
                )}
                {solved && (
                  <div className="learn-done" role="status">
                    <b>{step.goal ? "That is it." : "Done."}</b>
                    {last ? (
                      nextLesson ? (
                        <a className="btn solid" href={`/learn/${nextLesson.slug}`}>
                          Next lesson: {nextLesson.title}
                        </a>
                      ) : (
                        <a className="btn solid" href="/try">
                          Try your own on /try
                        </a>
                      )
                    ) : (
                      <button className="btn solid" onClick={() => go(at + 1)} disabled={busy}>
                        Next step
                      </button>
                    )}
                  </div>
                )}

                {step.goal && !solved && (
                  <div className="learn-help">
                    {step.hint && (hint ? <p className="learn-hint">{inline(step.hint)}</p> : <button onClick={() => setHint(true)}>Show a hint</button>)}
                    {solution ? (
                      <div>
                        <p className="learn-hint">One way to write it:</p>
                        <pre className="code-card learn-solution">{step.solution}</pre>
                        <button onClick={() => edit(step.solution)}>Put it in the editor</button>
                      </div>
                    ) : (
                      <button onClick={() => setSolution(true)}>Show one way</button>
                    )}
                  </div>
                )}
              </div>
            </div>

            {lesson.sql && (
              <details className="learn-sql">
                <summary>How SQL says the same thing</summary>
                <p>{lesson.sql.says}</p>
                <pre className="code-card">{lesson.sql.code}</pre>
              </details>
            )}
          </div>
        </section>
      </main>
      <Footer home="/" />
    </>
  );
}
