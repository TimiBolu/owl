import { ApiProvider } from "./api/ApiProvider";
import { Toaster } from "./components/Toaster";
import { ActivityView } from "./features/activity/ActivityView";
import { BenchmarksView } from "./features/benchmarks/BenchmarksView";
import { ConsoleView } from "./features/console/ConsoleView";
import { InsightsView } from "./features/insights/InsightsView";
import { Footer } from "./features/layout/Footer";
import { Header } from "./features/layout/Header";
import { Sidebar } from "./features/layout/Sidebar";
import { NotesView } from "./features/notes/NotesView";
import { SearchView } from "./features/search/SearchView";
import type { View } from "./state/appState";
import { useAppState } from "./state/AppStateContext";

function Main({ view }: { view: View }) {
  switch (view) {
    case "notes":
      return <NotesView />;
    case "search":
      return <SearchView />;
    case "insights":
      return <InsightsView />;
    case "activity":
      return <ActivityView />;
    case "console":
      return <ConsoleView />;
    case "benchmarks":
      return <BenchmarksView />;
  }
}

export function App() {
  const { state } = useAppState();
  return (
    <ApiProvider backend={state.backend} user={state.user}>
      <div className="flex min-h-screen flex-col">
        <Header />
        <div className="grid flex-1 grid-cols-1 md:grid-cols-[230px_minmax(0,1fr)]">
          <Sidebar />
          <main className="min-w-0 p-4">
            <Main view={state.view} />
          </main>
        </div>
        <Footer />
      </div>
      <Toaster />
    </ApiProvider>
  );
}
