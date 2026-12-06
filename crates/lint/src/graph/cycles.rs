//! Strongly connected components and one shortest cycle through each.

use std::collections::VecDeque;

/// Every strongly connected component that holds a cycle: two or more nodes,
/// or one node with an edge to itself. `edges[n]` lists the successors of
/// node `n`. Iterative Tarjan, so a deep graph cannot overflow the stack.
pub fn components(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    const UNSEEN: usize = usize::MAX;

    let count = edges.len();
    let mut index = vec![UNSEEN; count];
    let mut low = vec![0; count];
    let mut on_stack = vec![false; count];
    let mut stack = Vec::new();
    let mut next = 0;
    let mut found = Vec::new();

    for start in 0..count {
        if index[start] != UNSEEN {
            continue;
        }

        let mut work = vec![(start, 0)];

        while let Some(&mut (node, ref mut child)) = work.last_mut() {
            if *child == 0 && index[node] == UNSEEN {
                index[node] = next;
                low[node] = next;
                next += 1;
                stack.push(node);
                on_stack[node] = true;
            }

            if let Some(&successor) = edges[node].get(*child) {
                *child += 1;

                if index[successor] == UNSEEN {
                    work.push((successor, 0));
                } else if on_stack[successor] {
                    low[node] = low[node].min(index[successor]);
                }
                continue;
            }

            work.pop();

            if let Some(&(caller, _)) = work.last() {
                low[caller] = low[caller].min(low[node]);
            }

            if low[node] == index[node] {
                let mut component = Vec::new();

                while let Some(member) = stack.pop() {
                    on_stack[member] = false;
                    component.push(member);

                    if member == node {
                        break;
                    }
                }

                if component.len() > 1 || edges[node].contains(&node) {
                    component.sort_unstable();
                    found.push(component);
                }
            }
        }
    }

    found
}

/// The shortest cycle from `start` back to itself through `members`, as the
/// nodes visited, `start` first.
pub fn shortest(edges: &[Vec<usize>], members: &[usize], start: usize) -> Vec<usize> {
    let mut previous = vec![usize::MAX; edges.len()];
    let mut queue = VecDeque::from([start]);

    while let Some(node) = queue.pop_front() {
        for &successor in &edges[node] {
            if members.binary_search(&successor).is_err() {
                continue;
            }

            if successor == start {
                let mut path = vec![node];

                while let Some(&last) = path.last() {
                    match previous.get(last) {
                        Some(&before) if last != start && before != usize::MAX => path.push(before),
                        _ => break,
                    }
                }

                path.reverse();

                return path;
            }

            if previous[successor] == usize::MAX {
                previous[successor] = node;
                queue.push_back(successor);
            }
        }
    }

    vec![start]
}
