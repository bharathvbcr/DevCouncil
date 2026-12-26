# Pull request progress images

The live progress comment and the hosted App's in-progress checks show these
while a review runs. A pull request loads them from this repository's `main`
branch, so they work on private repositories too.

- `v1/` never changes. Comments already posted link to these exact files, and
  a test pins their hashes. Put a new drawing in `v2/` and change the base URL
  in `backend/go_orchestrator/devcouncil/prgate/progress.go`.
- Each file must stand alone: no scripts, fonts, or links to other files. GitHub
  shows them as plain images, where only CSS animation runs.
- Each file has a `prefers-reduced-motion` rule and still makes sense as a
  still picture.
- They only ever mean "still running". Never add a tick, cross or number: a
  picture must not carry a verdict.
