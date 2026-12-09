# A hands-on centerpivot demo

Phil should be able to start with two joined ACL nodes, try a scheduling decision,
and show what the controller, agent, and Nebraska each saw. A second terminal
should be able to watch the same demo or drive it from a script.

Run `pivot.py` for a numbered menu. Each choice runs the corresponding command:

| Menu | Commands | What they use |
|---|---|---|
| Environment | `status`, `up`, `down`, `serve` | The end-to-end lifecycle commands, the recorded COSI and CA, the bridge front, and Nebraska. Keep the front running in the menu, or in a foreground `serve` process for scripts. Reuse a healthy Nebraska database. |
| Site and nodes | `site`, `enable PRESET`, `disable`, `labels`, `label NODE KEY VALUE` | The harness kubeconfig, Site, source admission policy, and Nebraska app. Offer the test timings, the rebuild deadlines, and zero new slots. Edit the five demo labels on the live Nodes and show their values. |
| Observe | `view`, `watch`, `omaha` | The harness node/Machine sample, Site condition, blocked gauge, and Nebraska instances. An absent operator condition is shown as absent. Read recorded request/response pairs from either the running front or an earlier run. |
| Walkthroughs | `walk SCENARIO` | Restore the joined snapshots and run the registered scenario with its actual injections, waits, checks, and artifacts. Explain each step and pause before it. Group a phase wait and its injection so time spent reading cannot miss the phase. `--yes` runs the same walk unattended. |
| Recovery | `clear-hold NODE`, `channel` | Inspect the held Machine before removing only its state; select a package for the current app's channel through Nebraska's admin client. |

Use one environment at a time. `up` can replace a same-named kind cluster;
`down` deletes both VMs, their snapshots, kind, and Nebraska. A walk discards
changes since `joined`, including any holds. Describe those effects and require
explicit confirmation before proceeding. Confirm a hold removal again at its
own step, with the node and scope visible; don't clear an active update, an
outstanding grant, or unrecovered workloads. Scripted confirmation is `--yes`.
Stopping a walk leaves the environment available for inspection.

Unit tests drive menus and command handlers with fake Kubernetes, Nebraska,
and front records. Check command targets, preset values, state and request
rendering, missing data, refusal paths, and walkthrough prompts and ordering.
Run the full harness unittest discovery without a VM, cluster, or Nebraska.
