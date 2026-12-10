# Vendored accesskit_atspi_common

This is Rune's own copy of `accesskit_atspi_common` 0.21.1 (MIT OR
Apache-2.0, with code derived from Chromium under `LICENSE.chromium`):
anomalyco/rune's `vendor/accesskit_atspi_common` at
`9917f7d5adfcb9b37f6b0f1d85a82c2a1dcb2749`, the Rune revision Rex pins, which
is the crates.io release plus Rune's `vendor/accesskit_atspi_common.patch`.
The root `Cargo.toml` patches it by path in `[patch.crates-io]`, where Rex
used to name that Rune revision's git copy. The published crate ships no
license texts, so `LICENSE-MIT`, `LICENSE-APACHE` and `LICENSE.chromium` were
added from AccessKit's repository (`f0a9cb92`).

## Local patch

Rows a scroll brings into view reach AT-SPI
([#271](https://github.com/shuv1337/rex-rune/issues/271)).

AccessKit's `common_filter` leaves out a child of a node that clips its
children when the child's bounding box lies outside the node's, except for
the one next to a visible sibling. Rune sends a scroll view's rows in the
view's content space and moves only the view's own transform and bounds when
it scrolls, so a scroll changes which rows the filter keeps without changing
any row. AccessKit re-filters only the nodes an update changed
(`node_updated`), so the rows a scroll brought into view were never
registered on D-Bus and never announced (`CacheEvent::Added`): AT-SPI
clients listed them as children but could not read them, until something
rebuilt the whole tree (turning accessibility off and on).

In `src/adapter.rs`, `AdapterChangeHandler::node_updated` now calls
`refilter_clipped_children` for a node that is in the tree and clips its
children, when its bounds, transform or clipping changed. That compares each
child's old and new filter result, looking through the generic containers the
filter itself looks through, and adds or removes the ones that changed
(`filter_changed`, the transition `node_updated` already made for a changed
node). Adding and removing go through the handler's existing once-per-update
guards, so a row that also changed in the same update is added once. A
turn that changes nothing clipped costs nothing more.

Tests in `src/adapter.rs`: `scrolling_a_clipping_view_adds_rows_it_brings_into_view`
(rows directly under the view and through a generic container, scrolling down
and back), `growing_a_clipping_view_adds_rows_it_uncovers` and
`a_row_changed_in_the_same_update_as_the_scroll_is_added_once`. Without the
patch they fail with nothing added or removed. Run them from the Rex Rune
root:

```sh
cargo test --locked --manifest-path vendor/accesskit_atspi_common/Cargo.toml
```

`scripts/server-settings-x11.py` reads Settings rows through AT-SPI after
search scrolls to them, on a private bus and display, without asking the
client to publish its tree again.

## Removing the patch

Neither AccessKit (checked at `f0a9cb92`) nor Rune (checked at `16074edb`)
re-filters clipped children. When a Rune bump brings an
`accesskit_atspi_common` that does (the three tests above pass against it),
delete this directory and point the root `Cargo.toml` entry back at Rune's git
revision like its other registry patches. Until then, a Rune bump re-makes
this copy from Rune's `vendor/accesskit_atspi_common` at the new revision and
re-applies the change, keeping `Cargo.lock` and the vendored copy in step.
