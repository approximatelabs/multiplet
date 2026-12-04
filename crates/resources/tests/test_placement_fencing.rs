//! Placement fencing: control-plane epoch confirmation and withdrawal are verified
//! at the node API layer rather than NUMA host placement in this crate.

const WHY: &str = "see the ignore reason";

#[test]
#[ignore = "tests the node API's GET /info over the controller (NodeApiCase): not in this crate"]
fn test_the_node_says_it_fences() { let _ = WHY; }
