# Python API

The `ledgers` package (distribution `ledge-rs-py` on PyPI). This reference is generated from the package's type stubs, whose docstrings are the Rust doc comments of the bindings; CI checks they stay equal. New to `ledgers`? Start with the [Python quick start](quickstart.md).

## Repository

::: ledgers.Repository
    options:
      show_root_heading: false
      members_order: source
      filters: ["!^_"]
      heading_level: 3

## Catalog

::: ledgers.Catalog
    options:
      show_root_heading: false
      members_order: source
      filters: ["!^_"]
      heading_level: 3

## Tables

`Repository.read_table` returns a `TableReader`, which pandas (via PyArrow), Polars, PyArrow and DuckDB read through the Arrow `PyCapsule` interface. When `write_table`, `put` or `commit_files` has to cast a column so that the format can store it, it warns with a `TypeCoercionWarning`.

::: ledgers.TableReader
    options:
      heading_level: 3
      show_root_heading: true

::: ledgers.TypeCoercionWarning
    options:
      heading_level: 3
      show_root_heading: true

## Row diffs

`Repository.diff_rows` returns a `RowDiff`; its sides are `Rows`, which pandas, Polars, PyArrow and DuckDB read through the Arrow `PyCapsule` interface.

::: ledgers.RowDiff
    options:
      heading_level: 3
      show_root_heading: true

::: ledgers.Rows
    options:
      heading_level: 3
      show_root_heading: true
      filters: ["!^_"]

## Errors

Every error is a `LedgeError`. Some are also the matching standard exception, so `except FileNotFoundError:` works. On a server, each one corresponds to a problem `type` on [Errors](../errors.md).

::: ledgers.LedgeError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.NotFoundError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.AlreadyExistsError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.InvalidArgumentError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.ConflictError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.DirtyBranchError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.BranchProtectedError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.NoChangesError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.NothingToMergeError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.ConcurrentUpdateError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.AuthenticationError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.PermissionDeniedError
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.CommitCollectedError
    options: {heading_level: 3, show_root_heading: true}

## Return types

Metadata methods return shallowly immutable `dict` subclasses with typed attributes (so `pandas.DataFrame(...)`, `polars.DataFrame(...)`, `json.dumps(...)`, `pickle`, and `rec["field"]` all work alongside `rec.field`).

::: ledgers.CommitInfo
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.ObjectStat
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.Change
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.ListEntry
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.Locations
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.LocatedFile
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.FsckReport
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.FsckProblem
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.SignatureReport
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.SignatureProblem
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.GcReport
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.ObjectWriter
    options: {heading_level: 3, show_root_heading: true}
::: ledgers.RunBranch
    options: {heading_level: 3, show_root_heading: true}

## `ledge://` paths (fsspec)

`pip install "ledge-rs-py[fsspec]"` registers the `ledge://` protocol, so pandas, Polars, PyArrow and DuckDB read and write branches directly. See [design 0010](../design/0010-fsspec.md).

::: ledgers.fs
    options:
      show_root_heading: false
      members_order: source
      filters: ["!^_"]
      heading_level: 3
