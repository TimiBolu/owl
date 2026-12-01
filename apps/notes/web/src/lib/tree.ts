import type { Notebook } from "../api/types";

export interface NotebookNode {
  notebook: Notebook;
  children: NotebookNode[];
}

/**
 * The notebooks as a tree, in the order they came. A notebook whose
 * parent is not in the list is shown at the top, so that none is lost.
 */
export function notebookTree(notebooks: readonly Notebook[]): NotebookNode[] {
  const nodes = new Map<string, NotebookNode>(
    notebooks.map((notebook) => [notebook.id, { notebook, children: [] }]),
  );
  const top: NotebookNode[] = [];
  for (const node of nodes.values()) {
    const parent = node.notebook.parent === null ? undefined : nodes.get(node.notebook.parent);
    if (parent && parent !== node) parent.children.push(node);
    else top.push(node);
  }
  return top;
}
