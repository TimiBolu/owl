// A note's text as a vector of 64 numbers, the same in every backend. The
// rule is in apps/notes/README.md under "The embedding".
//
// Owl stores and searches vectors and does not make them. A real app would
// ask an embedding model; this stands in for one with nothing to install:
// each word adds one, signed, at a place chosen by its hash.

const PLACES = 64;

const STOP_WORDS = new Set(
  "the and of to in is it for on with a an that this are be as at by or so then into after how what does who".split(" "),
);

/** Only the 26 letters are lowered, so that every language does the same. */
function lowerAscii(text: string): string {
  return text.replace(/[A-Z]/g, (letter) => String.fromCharCode(letter.charCodeAt(0) + 32));
}

/** FNV-1a, 32 bits, over a word of ASCII letters and digits. */
function fnv1a(word: string): number {
  let hash = 2166136261;
  for (let at = 0; at < word.length; at++) {
    // Math.imul keeps the product to 32 bits, as the other languages do.
    hash = Math.imul(hash ^ word.charCodeAt(at), 16777619) >>> 0;
  }
  return hash;
}

/** The vector of a text, or null if it has no words that carry anything. */
export function embed(text: string): number[] | null {
  const vector = new Array<number>(PLACES).fill(0);
  for (const word of lowerAscii(text).match(/[a-z0-9]+/g) ?? []) {
    if (word.length < 2 || STOP_WORDS.has(word)) continue;
    const hash = fnv1a(word);
    const place = hash % PLACES;
    vector[place] = (vector[place] ?? 0) + ((hash & 0x80000000) === 0 ? 1 : -1);
  }
  const length = Math.sqrt(vector.reduce((sum, x) => sum + x * x, 0));
  if (length === 0) return null;
  return vector.map((x) => Math.round((x / length) * 1e6) / 1e6);
}

/** A note is about its title, its body and its tags. */
export function noteVector(title: string, body: string, tags: readonly string[]): number[] | null {
  return embed([title, body, tags.join(" ")].join(" "));
}
