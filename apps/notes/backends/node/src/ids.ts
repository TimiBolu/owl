import { randomInt } from "node:crypto";

const DIGITS = "0123456789abcdefghijklmnopqrstuvwxyz";

/** A new id: the prefix, the time in milliseconds in base 36, and four random base 36 digits. */
export function newId(prefix: string): string {
  let random = "";
  for (let at = 0; at < 4; at++) random += DIGITS[randomInt(36)];
  return prefix + Date.now().toString(36) + random;
}
