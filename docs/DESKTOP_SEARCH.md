# Desktop search for JSON records

## Proposed interaction

A Search section in the file sidebar lets readers find a value in the active JSON or NDJSON file. Show each result with its record and nested path so readers can distinguish identical previews. Keep the results visible while the user explores the tree.

Clicking a result opens the source record in the JSON view, expands its ancestors and the target container, selects the target, and scrolls it into view. A scalar target is selected and revealed. Activating the same container again uses its current expansion state to collapse or reopen just that node. Preserve sibling expansion. Up and Down move focus in the results. Enter activates the focused result. A double-click delivers one activation per physical click.

## From result to source node

[The file-engine change](https://github.com/anitnilay20/thoth/pull/161) retired the original search sidebar. Engine-backed files now render through the SDK DataView. Route a result activation to the JSON tree rendered by that view. Add an SDK navigation input if needed so the tree owns expansion, selection and scrolling together.

[The full-text index](https://github.com/anitnilay20/thoth/pull/197) ranks physical input lines. A line number can identify an NDJSON candidate, but formatted JSON can span many lines or contain multiple matches on one line. Resolve matches against parsed source records and carry a source record identifier plus a sequence of object keys and array indexes. Preserve literal dots and brackets in keys. In a sorted or filtered view, open the source collection before resolving a target. Never interpret the visible result rank as a source row number.

Bind a result to the tab, file revision and query generation that produced it. Build the index and resolve matches on a cancellable worker. Discard deliveries for an old generation. Clear the previous activation on file, tab or query changes. Route clicks and Enter through one activation handler, which reads the tree's live expansion state so a manual collapse takes effect on the next activation.

## Acceptance tests for the implementation

Use two records containing identical nested objects. Search for their common value. In a desktop test driven through the sidebar, activate the first container three times and verify visible child rows after each gesture. Select its counterpart in the second record and verify the selected path, scroll target and unaffected siblings. Repeat after manually collapsing an ancestor, after changing the query, and in a second tab containing the same file.

Exercise a scalar target, an array element and an object key containing a literal dot. Cover both a JSON array spread across lines and NDJSON with blank lines. Deliver an old worker result after changing files and verify it is ignored. Run the same activation assertions with keyboard focus and Enter. Link the implementation to [issue #62](https://github.com/anitnilay20/thoth/issues/62) when these transitions work in the desktop app.
