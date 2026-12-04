//! The navigable item map a panel publishes next to its state.
//!
//! A panel such as the transcript publishes a list that grows with history
//! (`item_map`). Serializing the whole list on every append is O(history), so
//! `rb.ui.state.set_panel` accepts three forms for it:
//!
//! - `item_map = [...]`: the full list. Replaces what is kept.
//! - `item_map_keep = n, item_map_tail = [...]`: keep the first `n` entries of
//!   what is kept, then append `tail`. Optional `item_map_len = m` is the
//!   length the publisher expects afterwards.
//! - neither: the list is unchanged (`item_map_unchanged = true`) or gone.
//!
//! The list lives in a slot next to the panel value so that it survives the
//! per-render reset of the value. `rb.ui.state.get_panel` returns the value
//! with the list merged back in when the last publish carried one (full or
//! tail), so callers see the same table either way.

use std::collections::BTreeMap;

use serde_json::Value;

/// Delta log entries kept for the consumer before falling back to a full copy.
const MAX_LOG: usize = 64;

#[derive(Debug, Default)]
pub struct ItemMapSlot {
    /// The kept list. `Value::Null` when there is none.
    map: Value,
    /// True when the last publish carried the list, so `get_panel` shows it.
    in_value: bool,
    /// Bumped on every change to `map`.
    generation: u64,
    /// Generation of the last change that was not an append (a replace).
    full_generation: u64,
    /// `(generation, keep)` of each tail stitch after `full_generation`.
    log: Vec<(u64, usize)>,
    /// Generation the draw consumer last took.
    consumed: u64,
    /// A tail did not fit the kept list. Counted for diagnostics.
    pub mismatches: u64,
}

/// What changed in a slot since the consumer last took it.
#[derive(Debug, PartialEq)]
pub enum ItemMapUpdate {
    Unchanged,
    /// Keep the first `keep` entries of the consumer's copy, append `tail`.
    Tail {
        keep: usize,
        tail: Vec<Value>,
    },
    /// Replace the consumer's copy. `Null` means there is no list.
    Full(Value),
}

impl ItemMapSlot {
    fn bump(&mut self) {
        self.generation += 1;
    }

    fn replace(&mut self, map: Value) {
        self.map = map;
        self.bump();
        self.full_generation = self.generation;
        self.log.clear();
    }

    fn stitch(&mut self, keep: usize, tail: Vec<Value>, expected_len: Option<usize>) -> bool {
        // An empty Lua table crosses as `{}`: an empty list.
        if matches!(&self.map, Value::Object(object) if object.is_empty()) {
            self.map = Value::Array(Vec::new());
        }
        let fits = matches!(&self.map, Value::Array(items) if items.len() >= keep);
        if !fits {
            // The publisher believes we hold a list we do not. Drop it so a
            // consumer never sees a wrong one. `store_panel` reports the
            // refusal and `set_panel` returns false, so the publisher sends
            // the whole list at once.
            self.mismatches += 1;
            self.replace(Value::Null);
            return false;
        }
        if let Value::Array(items) = &mut self.map {
            items.truncate(keep);
            items.extend(tail);
            if expected_len.is_some_and(|len| len != items.len()) {
                self.mismatches += 1;
            }
        }
        self.bump();
        if self.log.len() >= MAX_LOG {
            self.full_generation = self.generation;
            self.log.clear();
        } else {
            self.log.push((self.generation, keep));
        }
        true
    }

    /// What the consumer must do to match the slot, and mark it consumed.
    pub fn take_update(&mut self) -> ItemMapUpdate {
        let seen = self.consumed;
        self.consumed = self.generation;
        if seen == self.generation {
            return ItemMapUpdate::Unchanged;
        }
        if seen < self.full_generation {
            return ItemMapUpdate::Full(self.map.clone());
        }
        let keep = self
            .log
            .iter()
            .filter(|(generation, _)| *generation > seen)
            .map(|(_, keep)| *keep)
            .min();
        match (&self.map, keep) {
            (Value::Array(items), Some(keep)) if items.len() >= keep => ItemMapUpdate::Tail {
                keep,
                tail: items[keep..].to_vec(),
            },
            _ => ItemMapUpdate::Full(self.map.clone()),
        }
    }

    /// A copy of the list, for a consumer that lost its own.
    pub fn full(&self) -> Value {
        self.map.clone()
    }
}

/// Store a panel value, splitting the item map out of it into the slot.
/// False when a tail did not fit the kept list and was refused: the value is
/// stored without a list and the publisher must send the whole one.
pub fn store_panel(
    states: &mut BTreeMap<String, Value>,
    slots: &mut BTreeMap<String, ItemMapSlot>,
    panel_id: String,
    mut value: Value,
) -> bool {
    let mut in_value = false;
    let mut accepted = true;
    if let Some(obj) = value.as_object_mut() {
        let tail = obj.remove("item_map_tail");
        let keep = obj.remove("item_map_keep").and_then(|v| v.as_u64());
        let len = obj
            .remove("item_map_len")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);
        let full = obj.remove("item_map");
        let unchanged = obj.get("item_map_unchanged").and_then(Value::as_bool) == Some(true);
        if let (Some(keep), Some(tail)) = (keep, tail) {
            // An empty Lua table crosses as `{}`.
            let tail = match tail {
                Value::Array(items) => items,
                _ => Vec::new(),
            };
            in_value = slots
                .entry(panel_id.clone())
                .or_default()
                .stitch(keep as usize, tail, len);
            accepted = in_value;
        } else if let Some(full) = full {
            slots.entry(panel_id.clone()).or_default().replace(full);
            in_value = true;
        } else if !unchanged && let Some(slot) = slots.get_mut(&panel_id) {
            slot.replace(Value::Null);
        }
    }
    if let Some(slot) = slots.get_mut(&panel_id) {
        slot.in_value = in_value;
    }
    states.insert(panel_id, value);
    accepted
}

/// The panel value as Lua sees it: the stored value plus the list when the last
/// publish carried one.
pub fn merged_panel(
    states: &BTreeMap<String, Value>,
    slots: &BTreeMap<String, ItemMapSlot>,
    panel_id: &str,
) -> Option<Value> {
    let mut value = states.get(panel_id)?.clone();
    if let (Some(slot), Some(obj)) = (slots.get(panel_id), value.as_object_mut())
        && slot.in_value
        && !slot.map.is_null()
    {
        obj.insert("item_map".to_string(), slot.map.clone());
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn items(range: std::ops::Range<usize>) -> Vec<Value> {
        range
            .map(|i| json!({"item_id": format!("i{i}"), "start_row": i}))
            .collect()
    }

    fn publish(
        states: &mut BTreeMap<String, Value>,
        slots: &mut BTreeMap<String, ItemMapSlot>,
        value: Value,
    ) {
        store_panel(states, slots, "transcript".into(), value);
    }

    #[test]
    fn tail_stitched_equals_full_publish() {
        let (mut ts, mut tl) = (BTreeMap::new(), BTreeMap::new());
        let (mut fs, mut fl) = (BTreeMap::new(), BTreeMap::new());
        publish(
            &mut ts,
            &mut tl,
            json!({"item_map": items(0..10), "total_rows": 10}),
        );
        publish(
            &mut fs,
            &mut fl,
            json!({"item_map": items(0..10), "total_rows": 10}),
        );
        // Append two, then reopen at 8 (the last entries changed) and append.
        for (keep, end) in [(10, 12), (8, 15), (15, 15), (3, 4)] {
            publish(
                &mut ts,
                &mut tl,
                json!({"item_map_keep": keep, "item_map_tail": items(keep..end),
                       "item_map_len": end, "total_rows": end}),
            );
            publish(
                &mut fs,
                &mut fl,
                json!({"item_map": items(0..end), "total_rows": end}),
            );
            assert_eq!(
                merged_panel(&ts, &tl, "transcript"),
                merged_panel(&fs, &fl, "transcript")
            );
        }
        assert_eq!(tl["transcript"].mismatches, 0);
    }

    #[test]
    fn unchanged_keeps_list_out_of_the_value_but_in_the_slot() {
        let (mut s, mut l) = (BTreeMap::new(), BTreeMap::new());
        publish(&mut s, &mut l, json!({"item_map": items(0..3)}));
        publish(&mut s, &mut l, json!({"item_map_unchanged": true}));
        let got = merged_panel(&s, &l, "transcript").unwrap();
        assert!(got.get("item_map").is_none());
        publish(
            &mut s,
            &mut l,
            json!({"item_map_keep": 3, "item_map_tail": items(3..5)}),
        );
        let got = merged_panel(&s, &l, "transcript").unwrap();
        assert_eq!(got["item_map"], json!(items(0..5)));
    }

    #[test]
    fn a_tail_without_a_base_drops_the_list() {
        let (mut s, mut l) = (BTreeMap::new(), BTreeMap::new());
        publish(
            &mut s,
            &mut l,
            json!({"item_map_keep": 4, "item_map_tail": items(4..6)}),
        );
        assert_eq!(l["transcript"].mismatches, 1);
        assert!(
            merged_panel(&s, &l, "transcript")
                .unwrap()
                .get("item_map")
                .is_none()
        );
    }

    #[test]
    fn a_refused_tail_is_reported_and_a_full_publish_recovers() {
        let (mut s, mut l) = (BTreeMap::new(), BTreeMap::new());
        publish(&mut s, &mut l, json!({"item_map": items(0..3)}));
        l.remove("transcript");
        let ok = store_panel(
            &mut s,
            &mut l,
            "transcript".into(),
            json!({"item_map_keep": 3, "item_map_tail": items(3..5)}),
        );
        assert!(!ok);
        let ok = store_panel(
            &mut s,
            &mut l,
            "transcript".into(),
            json!({"item_map": items(0..5)}),
        );
        assert!(ok);
        let got = merged_panel(&s, &l, "transcript").unwrap();
        assert_eq!(got["item_map"], json!(items(0..5)));
    }

    #[test]
    fn an_empty_full_map_takes_a_tail() {
        let (mut s, mut l) = (BTreeMap::new(), BTreeMap::new());
        publish(&mut s, &mut l, json!({"item_map": {}}));
        let ok = store_panel(
            &mut s,
            &mut l,
            "transcript".into(),
            json!({"item_map_keep": 0, "item_map_tail": items(0..2)}),
        );
        assert!(ok);
        let got = merged_panel(&s, &l, "transcript").unwrap();
        assert_eq!(got["item_map"], json!(items(0..2)));
    }

    #[test]
    fn an_empty_tail_crosses_as_an_object() {
        let (mut s, mut l) = (BTreeMap::new(), BTreeMap::new());
        publish(&mut s, &mut l, json!({"item_map": items(0..3)}));
        publish(
            &mut s,
            &mut l,
            json!({"item_map_keep": 3, "item_map_tail": {}}),
        );
        let got = merged_panel(&s, &l, "transcript").unwrap();
        assert_eq!(got["item_map"], json!(items(0..3)));
    }

    #[test]
    fn the_consumer_sees_tail_deltas_and_the_smallest_keep() {
        let (mut s, mut l) = (BTreeMap::new(), BTreeMap::new());
        publish(&mut s, &mut l, json!({"item_map": items(0..5)}));
        let slot = l.get_mut("transcript").unwrap();
        assert!(matches!(slot.take_update(), ItemMapUpdate::Full(_)));
        assert_eq!(slot.take_update(), ItemMapUpdate::Unchanged);
        // Two publishes before the consumer looks: keep 5 then keep 4.
        publish(
            &mut s,
            &mut l,
            json!({"item_map_keep": 5, "item_map_tail": items(5..7)}),
        );
        publish(
            &mut s,
            &mut l,
            json!({"item_map_keep": 4, "item_map_tail": items(4..8)}),
        );
        let slot = l.get_mut("transcript").unwrap();
        assert_eq!(
            slot.take_update(),
            ItemMapUpdate::Tail {
                keep: 4,
                tail: items(4..8)
            }
        );
        // A replace in between forces a full copy.
        publish(
            &mut s,
            &mut l,
            json!({"item_map_keep": 8, "item_map_tail": items(8..9)}),
        );
        publish(&mut s, &mut l, json!({"item_map": items(0..2)}));
        let slot = l.get_mut("transcript").unwrap();
        assert_eq!(slot.take_update(), ItemMapUpdate::Full(json!(items(0..2))));
    }
}
