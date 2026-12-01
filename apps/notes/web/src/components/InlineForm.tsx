import { type SyntheticEvent, type ReactNode, useState } from "react";
import { Button } from "./Button";
import { TextInput } from "./Field";

interface Props {
  /** What the box is for, read out by a screen reader. */
  label: string;
  placeholder: string;
  button: string;
  pending: boolean;
  /** Called with the trimmed text. Call `done` once it has been accepted, to empty the box. */
  onSubmit: (text: string, done: () => void) => void;
  /** Controls placed before the text box, inside the same form. */
  before?: ReactNode;
}

/** One line of text and a button: add a tag, an item, a notebook. */
export function InlineForm({ label, placeholder, button, pending, onSubmit, before }: Props) {
  const [text, setText] = useState("");
  const submit = (event: SyntheticEvent) => {
    event.preventDefault();
    const trimmed = text.trim();
    if (trimmed === "" || pending) return;
    onSubmit(trimmed, () => {
      setText("");
    });
  };
  return (
    <form className="mt-1.5 flex flex-wrap gap-1.5" onSubmit={submit}>
      {before}
      <TextInput
        className="flex-[1_1_6em]"
        aria-label={label}
        placeholder={placeholder}
        value={text}
        onChange={(event) => {
          setText(event.target.value);
        }}
      />
      <Button type="submit" disabled={pending || text.trim() === ""}>
        {button}
      </Button>
    </form>
  );
}
