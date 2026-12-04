//! The one decision (RECLAIM.md): from the node's shortfall and each VM's guarantee,
//! limit, grant and use, which grants change and which VMs are killed. Pure.

/// Smaller grant changes are not worth a balloon move.
pub const MIN_STEP_MIB: i64 = 32;

/// The node as the decision sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Node {
    /// Host memory to free now (a bound below its floor, back to floor + hysteresis).
    pub short_mib: f64,
    /// Pool MiB fleets waiting to start need backed, less grants already being returned.
    pub owed_mib: f64,
    /// What lending may grant now under host memory (0 while anything waits or free
    /// memory is low), and under the pool's grants (the ledger).
    pub host_spare_mib: f64,
    pub pool_room_mib: f64,
    pub now: f64,
    pub deadline_s: f64,
}

/// A reclaim in flight: the grant the VM was asked down to, and when.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Asked {
    pub grant_mib: i64,
    pub at: f64,
}

/// One VM that may burst, alive and running, with no restart in flight.
#[derive(Clone, Debug, PartialEq)]
pub struct Vm {
    pub guarantee_mib: i64,
    pub limit_mib: i64,
    /// What its balloon leaves it: limit less balloon target.
    pub grant_mib: i64,
    /// What it holds (resident less VMM overhead).
    pub used_mib: f64,
    /// Where its balloon got, as a grant (limit less balloon actual), when known.
    pub reached_mib: Option<i64>,
    /// Killed ``reclaim.restart_limit`` times: it stays at its guarantee.
    pub held: bool,
    pub asked: Option<Asked>,
}

impl Vm {
    /// Burst it holds within its grant.
    fn in_use(&self, grant: i64) -> i64 {
        (self.used_mib.ceil() as i64).min(grant) - self.guarantee_mib
    }
    /// Grant above its guarantee it does not use.
    fn unused(&self, grant: i64) -> i64 {
        grant - (self.used_mib.ceil() as i64).max(self.guarantee_mib)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Move the VM's balloon so that it leaves ``grant_mib``.
    Grant { vm: usize, grant_mib: i64, why: Why },
    /// Kill the VM and restart it at its guarantee.
    Kill { vm: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The host or the pool is short.
    Reclaim,
    /// Grant it was not using, for a VM that needs it.
    Rebalance,
    /// Lent above its grant.
    Lend,
    /// Its reclaim missed the deadline after the shortfall passed: keep what came back.
    Hold,
}

/// Every step of one pass, in the order given: kills, then grant changes.
pub fn decide(node: &Node, vms: &[Vm]) -> Vec<Step> {
    let mut grant: Vec<i64> = vms.iter().map(|v| v.grant_mib).collect();
    let mut steps = Vec::new();
    let short = node.short_mib.max(0.0);
    let owed = node.owed_mib.max(0.0);
    let pressed = short > 0.0 || owed > 0.0;

    // Reclaims in flight: what they still free counts; an overdue one is killed while
    // the node is still short, most burst first, only as many as the shortfall needs.
    let mut host_need = short;
    let mut pool_need = owed;
    let mut overdue = Vec::new();
    for (i, v) in vms.iter().enumerate() {
        let Some(asked) = v.asked else { continue };
        if node.now - asked.at >= node.deadline_s {
            overdue.push(i);
        } else {
            host_need -= (v.used_mib - asked.grant_mib as f64).max(0.0);
        }
    }
    overdue.sort_by(|&a, &b| vms[b].used_mib.total_cmp(&vms[a].used_mib));
    for &i in &overdue {
        let v = &vms[i];
        if !pressed {
            let kept = v.reached_mib.unwrap_or(v.used_mib.ceil() as i64);
            steps.push(Step::Grant { vm: i, grant_mib: kept.clamp(v.grant_mib, v.limit_mib), why: Why::Hold });
        } else if host_need > 0.0 || pool_need > 0.0 {
            steps.push(Step::Kill { vm: i });
            let frees = (v.used_mib - v.guarantee_mib as f64).max(0.0);
            host_need -= frees;
            pool_need -= (v.grant_mib - v.guarantee_mib) as f64;
        }
    }

    let free: Vec<usize> = (0..vms.len()).filter(|&i| vms[i].asked.is_none()).collect();
    if pressed {
        // A VM holding more than its grant is not giving memory back: it is asked again,
        // which starts its deadline.
        for &i in &free {
            let over = vms[i].used_mib - vms[i].grant_mib as f64;
            if over > MIN_STEP_MIB as f64 {
                steps.push(Step::Grant { vm: i, grant_mib: vms[i].grant_mib, why: Why::Reclaim });
                host_need -= over;
            }
        }
        // Grant a VM does not use first: it costs the VM nothing, but it holds no host
        // memory, so it only helps the pool.
        if pool_need > 0.0 {
            pool_need = take_unused(vms, &free, &mut grant, pool_need);
        }
        // Then burst in use, the VM with the most first, never below a guarantee.
        let mut order = free.clone();
        order.sort_by_key(|&i| std::cmp::Reverse(vms[i].in_use(grant[i])));
        for i in order {
            let need = host_need.max(pool_need);
            if need <= 0.0 {
                break;
            }
            let in_use = vms[i].in_use(grant[i]);
            if in_use < MIN_STEP_MIB {
                continue;
            }
            // It keeps what it uses less what is taken: grant it was not using goes too.
            let take = in_use.min((need.ceil() as i64).max(MIN_STEP_MIB));
            let before = grant[i];
            grant[i] = vms[i].guarantee_mib + in_use - take;
            host_need -= take as f64;
            pool_need -= (before - grant[i]) as f64;
        }
        push_changes(vms, &grant, Why::Reclaim, &mut steps);
        return steps;
    }

    // Lend to VMs using nearly all of their grant, fullest first, each up to its limit.
    let mut needy: Vec<usize> = free
        .iter()
        .copied()
        .filter(|&i| {
            let v = &vms[i];
            !v.held && v.grant_mib < v.limit_mib && (v.grant_mib as f64 - v.used_mib) <= (v.grant_mib / 8) as f64
        })
        .collect();
    needy.sort_by(|&a, &b| (vms[a].grant_mib as f64 - vms[a].used_mib).total_cmp(&(vms[b].grant_mib as f64 - vms[b].used_mib)));
    let host_spare = node.host_spare_mib.max(0.0).floor() as i64;
    let pool_room = node.pool_room_mib.max(0.0).floor() as i64;
    let mut budget = host_spare.min(pool_room);
    let mut unmet = 0;
    for &i in &needy {
        let want = vms[i].limit_mib - grant[i];
        let give = want.min(budget);
        if give >= MIN_STEP_MIB || (give == want && give > 0) {
            grant[i] += give;
            budget -= give;
        }
        unmet += vms[i].limit_mib - grant[i];
    }
    push_changes(vms, &grant, Why::Lend, &mut steps);
    // What the pool cannot grant, though the host has it, comes from grant other VMs
    // do not use.
    let unmet = unmet.min(host_spare - host_spare.min(pool_room));
    if unmet >= MIN_STEP_MIB {
        let mut is_needy = vec![false; vms.len()];
        for &i in &needy {
            is_needy[i] = true;
        }
        let others: Vec<usize> = free.iter().copied().filter(|&i| !is_needy[i]).collect();
        let before = grant.clone();
        take_unused(vms, &others, &mut grant, unmet as f64);
        for &i in &others {
            if grant[i] != before[i] {
                steps.push(Step::Grant { vm: i, grant_mib: grant[i], why: Why::Rebalance });
            }
        }
    }
    steps
}

/// Take grant the VMs in ``among`` do not use, most first, until ``need`` is covered.
fn take_unused(vms: &[Vm], among: &[usize], grant: &mut [i64], mut need: f64) -> f64 {
    let mut order = among.to_vec();
    order.sort_by_key(|&i| std::cmp::Reverse(vms[i].unused(grant[i])));
    for i in order {
        if need <= 0.0 {
            break;
        }
        let unused = vms[i].unused(grant[i]);
        if unused < MIN_STEP_MIB {
            continue;
        }
        let take = unused.min((need.ceil() as i64).max(MIN_STEP_MIB));
        grant[i] -= take;
        need -= take as f64;
    }
    need
}

/// A step for every VM whose grant changed; a VM already asked keeps its step, at the new grant.
fn push_changes(vms: &[Vm], grant: &[i64], why: Why, steps: &mut Vec<Step>) {
    let mut step_of: Vec<Option<usize>> = vec![None; vms.len()];
    for (idx, s) in steps.iter().enumerate() {
        let vm = match *s {
            Step::Grant { vm, .. } | Step::Kill { vm } => vm,
        };
        if vm < step_of.len() && step_of[vm].is_none() {
            step_of[vm] = Some(idx);
        }
    }
    for (i, v) in vms.iter().enumerate() {
        match step_of[i].map(|idx| &mut steps[idx]) {
            Some(Step::Grant { grant_mib, why: Why::Reclaim, .. }) => *grant_mib = grant[i],
            Some(_) => {}
            None if grant[i] != v.grant_mib => steps.push(Step::Grant { vm: i, grant_mib: grant[i], why }),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vm(guarantee: i64, limit: i64, grant: i64, used: f64) -> Vm {
        Vm { guarantee_mib: guarantee, limit_mib: limit, grant_mib: grant, used_mib: used, reached_mib: None, held: false, asked: None }
    }

    fn node(short: f64, owed: f64, spare: f64, room: f64) -> Node {
        Node { short_mib: short, owed_mib: owed, host_spare_mib: spare, pool_room_mib: room, now: 100.0, deadline_s: 20.0 }
    }

    fn grants(steps: &[Step]) -> Vec<(usize, i64, Why)> {
        steps.iter().filter_map(|s| match s { Step::Grant { vm, grant_mib, why } => Some((*vm, *grant_mib, *why)), _ => None }).collect()
    }

    fn kills(steps: &[Step]) -> Vec<usize> {
        steps.iter().filter_map(|s| match s { Step::Kill { vm } => Some(*vm), _ => None }).collect()
    }

    #[test]
    fn nothing_happens_on_a_quiet_node() {
        assert!(decide(&node(0.0, 0.0, 0.0, 0.0), &[vm(512, 4096, 2048, 1000.0)]).is_empty());
    }

    #[test]
    fn a_shortfall_never_takes_a_vm_below_its_guarantee() {
        let vms = [vm(512, 4096, 4096, 3000.0), vm(1024, 2048, 2048, 2000.0)];
        let steps = decide(&node(1e9, 0.0, 0.0, 0.0), &vms);
        assert_eq!(grants(&steps), [(0, 512, Why::Reclaim), (1, 1024, Why::Reclaim)]);
    }

    #[test]
    fn the_most_burst_in_use_gives_first_and_only_the_shortfall() {
        let vms = [vm(512, 4096, 1024, 1000.0), vm(512, 4096, 4096, 3000.0)];
        let steps = decide(&node(1000.0, 0.0, 0.0, 0.0), &vms);
        assert_eq!(grants(&steps), [(1, 2000, Why::Reclaim)]);
    }

    #[test]
    fn a_waiting_fleet_takes_unused_grant_before_burst_in_use() {
        let vms = [vm(512, 4096, 4096, 3900.0), vm(512, 4096, 4096, 600.0)];
        let steps = decide(&node(0.0, 2000.0, 0.0, 0.0), &vms);
        assert_eq!(grants(&steps), [(1, 4096 - 2000, Why::Reclaim)]);
        // More than all unused grant: the rest from burst in use.
        let steps = decide(&node(0.0, 4000.0, 0.0, 0.0), &vms);
        assert_eq!(grants(&steps), [(0, 3900 - 308, Why::Reclaim), (1, 600, Why::Reclaim)]);
    }

    #[test]
    fn a_reclaim_in_flight_counts_and_is_not_asked_twice() {
        let mut asked = vm(512, 4096, 1024, 3000.0);
        asked.asked = Some(Asked { grant_mib: 1024, at: 95.0 });
        let other = vm(512, 4096, 4096, 3000.0);
        // 1976 MiB still to come from the first covers most of 2500: 524 from the second.
        let steps = decide(&node(2500.0, 0.0, 0.0, 0.0), &[asked, other]);
        assert_eq!(grants(&steps), [(1, 3000 - 524, Why::Reclaim)]);
    }

    #[test]
    fn an_overdue_vm_is_killed_while_short_and_held_once_the_shortfall_is_gone() {
        let mut stuck = vm(512, 4096, 512, 3000.0);
        stuck.asked = Some(Asked { grant_mib: 512, at: 70.0 });
        stuck.reached_mib = Some(2800);
        assert_eq!(kills(&decide(&node(500.0, 0.0, 0.0, 0.0), &[stuck.clone()])), [0]);
        assert_eq!(grants(&decide(&node(0.0, 0.0, 9e9, 9e9), &[stuck])), [(0, 2800, Why::Hold)]);
    }

    #[test]
    fn only_as_many_overdue_vms_are_killed_as_the_shortfall_needs() {
        let overdue = |used: f64| {
            let mut v = vm(512, 4096, 512, used);
            v.asked = Some(Asked { grant_mib: 512, at: 0.0 });
            v
        };
        let steps = decide(&node(1000.0, 0.0, 0.0, 0.0), &[overdue(1600.0), overdue(3000.0)]);
        assert_eq!(kills(&steps), [1]); // the one with most burst frees 2488 alone
    }

    #[test]
    fn a_vm_holding_more_than_its_grant_is_asked_again_while_short() {
        let steps = decide(&node(500.0, 0.0, 0.0, 0.0), &[vm(512, 4096, 512, 3000.0)]);
        assert_eq!(grants(&steps), [(0, 512, Why::Reclaim)]);
    }

    #[test]
    fn lending_goes_to_the_fullest_vm_first_up_to_its_limit_within_the_budget() {
        let vms = [vm(512, 4096, 1024, 1000.0), vm(512, 4096, 1024, 1020.0), vm(512, 4096, 1024, 100.0)];
        let steps = decide(&node(0.0, 0.0, 4000.0, 1e9), &vms);
        assert_eq!(grants(&steps), [(0, 1024 + 928, Why::Lend), (1, 4096, Why::Lend)]);
    }

    #[test]
    fn a_held_vm_is_never_lent() {
        let mut held = vm(512, 4096, 512, 512.0);
        held.held = true;
        assert!(decide(&node(0.0, 0.0, 9e9, 9e9), &[held]).is_empty());
    }

    #[test]
    fn when_only_the_pool_is_short_of_room_unused_grant_moves_to_a_vm_that_needs_it() {
        let vms = [vm(512, 4096, 1024, 1000.0), vm(512, 4096, 4096, 600.0)];
        let steps = decide(&node(0.0, 0.0, 9e9, 0.0), &vms);
        assert_eq!(grants(&steps), [(1, 4096 - 3072, Why::Rebalance)]);
        // The host has no room either: moving grant would not let anyone grow.
        assert!(decide(&node(0.0, 0.0, 0.0, 0.0), &vms).is_empty());
    }
}
