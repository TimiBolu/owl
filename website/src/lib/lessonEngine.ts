// The engine as the lessons see it: one that holds its database in memory, so a lesson can start
// over as often as it likes and never touches what /try keeps. See public/owl/lesson-worker.js.

import type { Answer, Loading, Stopped } from "./owl";

type Reply = { id: number; result: Answer };
type Told = { loading?: Loading; stopped?: Stopped; ready?: boolean };

export class LessonEngine {
  private worker: Worker;
  private waiting = new Map<number, (answer: Answer) => void>();
  private asked = 0;
  onFailure: (message: string) => void = () => {};
  onLoading: (loading: Loading) => void = () => {};
  onStopped: (stopped: Stopped) => void = () => {};
  onReady: () => void = () => {};

  constructor() {
    this.worker = new Worker("/owl/lesson-worker.js", { type: "module" });
    this.worker.onmessage = ({ data }: MessageEvent<Reply | Told>) => {
      if (!("id" in data)) {
        if (data.loading) this.onLoading(data.loading);
        if (data.stopped) this.onStopped(data.stopped);
        if (data.ready) this.onReady();
        return;
      }
      this.waiting.get(data.id)?.(data.result);
      this.waiting.delete(data.id);
    };
    this.worker.onerror = (event) => this.onFailure(event.message || "the engine did not start");
  }

  private ask(kind: "run" | "reset", source: string) {
    return new Promise<Answer>((answered) => {
      const id = ++this.asked;
      this.waiting.set(id, answered);
      this.worker.postMessage({ id, kind, source });
    });
  }

  /** Begin a new, empty database and run `setup` in it. */
  reset(setup: string) {
    return this.ask("reset", setup);
  }

  /** Run OQL in the database as it is. */
  run(source: string) {
    return this.ask("run", source);
  }

  close() {
    this.worker.terminate();
  }
}
