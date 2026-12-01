// The last request a backend answered, for the foot of the page.

import type { Answered } from "../api/client";

export interface LastAnswer extends Answered {
  backend: string;
}

let last: LastAnswer | null = null;
const listeners = new Set<() => void>();

export function recordAnswer(answer: LastAnswer): void {
  last = answer;
  for (const listener of listeners) listener();
}

export function subscribeToAnswers(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function lastAnswer(): LastAnswer | null {
  return last;
}
