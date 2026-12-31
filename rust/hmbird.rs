// ============================================================================
//  hmbird.rs —— 一加风驰（hmbird_II / sched_ext）纯只读探测
//
//  v6.0 精简原则：严禁修改任何风驰实验系数或线程属性节点；
//  仅只读探测风驰节点与当前内核 sched_ext ops，供 game_mode=official / camera
//  零冲突让渡与 doctor 诊断使用。
// ============================================================================
use crate::state::st;
use crate::topo::gov_of;
use crate::util::*;

pub fn detect() {
    st().hm.present = is_dir(&st().p.hm);
}

/// 任一 policy 的 governor 是 hmbird/scx 即视为风驰正在接管选频
pub fn live() -> bool {
    (0..st().pol.len()).any(|i| {
        let g = gov_of(i as isize);
        g.contains("hmbird") || g.contains("scx")
    })
}

pub fn scx_ops() -> String {
    let sys = st().p.sys.clone();
    for rel in ["kernel/sched_ext/root/ops", "kernel/sched_ext/state"] {
        if let Some(v) = rdline(&format!("{}/{}", sys, rel)) {
            if !v.is_empty() {
                return v;
            }
        }
    }
    "-".into()
}
