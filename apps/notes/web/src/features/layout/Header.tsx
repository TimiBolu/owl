import { type SyntheticEvent, useState } from "react";
import { BACKENDS, isBackendName } from "../../api/backends";
import { useHealth, useUsers } from "../../api/queries";
import { Select, TextInput } from "../../components/Field";
import { useAppState } from "../../state/AppStateContext";

export function Header() {
  const { state, actions } = useAppState();
  // Remounting on a new search keeps the box showing what was last searched for.
  return (
    <header className="flex flex-wrap items-center gap-x-4 gap-y-2.5 border-b border-line px-4 py-2.5">
      <a
        href={window.location.pathname}
        className="rounded-sm text-lg font-bold text-ink no-underline"
        onClick={(event) => {
          event.preventDefault();
          actions.home();
        }}
      >
        Notes <span className="font-medium text-accent">on Owl</span>
      </a>
      <SearchBox key={state.q} initial={state.view === "search" ? state.q : ""} onSearch={actions.search} />
      <BackendPicker />
      <UserPicker />
    </header>
  );
}

function SearchBox({ initial, onSearch }: { initial: string; onSearch: (q: string) => void }) {
  const [text, setText] = useState(initial);
  const submit = (event: SyntheticEvent) => {
    event.preventDefault();
    onSearch(text);
  };
  return (
    <form role="search" className="flex-[1_1_220px]" onSubmit={submit}>
      <TextInput
        type="search"
        className="w-full"
        aria-label="Search notes"
        placeholder="Search by meaning and by the words"
        value={text}
        onChange={(event) => {
          setText(event.target.value);
        }}
      />
    </form>
  );
}

function BackendPicker() {
  const { state, actions } = useAppState();
  const health = useHealth();
  const about = health.data
    ? `${health.data.language}, asking Owl ${health.data.owl.version}`
    : health.isError
      ? "This backend is not answering"
      : undefined;
  return (
    <label className="text-[13px] whitespace-nowrap text-soft" title={about}>
      Backend{" "}
      <Select
        value={state.backend}
        onChange={(event) => {
          if (isBackendName(event.target.value)) actions.chooseBackend(event.target.value);
        }}
      >
        {BACKENDS.map((backend) => (
          <option key={backend.name} value={backend.name}>
            {backend.name}
          </option>
        ))}
      </Select>
    </label>
  );
}

function UserPicker() {
  const { state, actions } = useAppState();
  const users = useUsers();
  const known = users.data ?? [];
  return (
    <label className="text-[13px] whitespace-nowrap text-soft">
      As{" "}
      <Select
        value={state.user}
        onChange={(event) => {
          actions.chooseUser(event.target.value);
        }}
      >
        {/* The chosen user is always offered, even before the list arrives or if they are not in it. */}
        {!known.some((user) => user.id === state.user) && <option value={state.user}>{state.user}</option>}
        {known.map((user) => (
          <option key={user.id} value={user.id}>
            {user.name}
          </option>
        ))}
      </Select>
    </label>
  );
}
