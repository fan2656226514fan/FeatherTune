// SPDX-License-Identifier: GPL-2.0
/*
 * cvchg 内核辅助模块 —— 一加 15 / 一加 13 多协议恒压充电辅助（兼容 ColorOS 15~17 / GKI 6.6~6.12）
 *
 * Adapted from aapplle/op13-cvchg (GPL-2.0) for OnePlus 15 (SM8850, ColorOS 17, Linux 6.12 GKI)
 * and FeatherTune integration.
 * Original design & copyright (C) 2025 aapplle <https://github.com/aapplle/op13-cvchg>.
 *
 * 四个运行期可逆机制（都在厂商驱动 oplus_chg_v2.ko 内，零硬编码偏移、默认全关、停用/卸载原子还原）：
 *
 *  A) 阶梯末档改写 kprobe（puc_strategy_get_data 的 v2 实现）
 *     把三方 PPS/UFCS 充电曲线末档的 target_vbat 抬到 ladder_vbat（由用户态按机型 DT 安全上限写入），
 *     避免策略在 4500mV 提前 curve exit 掉回 5V。
 *     通过全局锚点 puc2_strategy_register 动态解析描述符，自动扫描 desc+{0x38,0x40,0x30,0x48}
 *     （ColorOS 15/16 在 +0x38，OnePlus 15 ColorOS 17 在 +0x40）并以结构偏移(0x200..0x800) +
 *     0x14 行步长双重指纹锁定，任一步失败则 fail-closed 不注册。
 *
 *  B) 满充票拦截 kprobe（vote）
 *     仅针对 PPS_DISABLE / PPS_NOT_ALLOW / UFCS_DISABLE / UFCS_NOT_ALLOW 四条 votable，
 *     撤除 CHG_FULL_VOTER / CHG_FULL_COOL_VOTER / CHG_FULL_WARM_VOTER 满充票；
 *     绝不触碰 CHG_DISABLE / VOOC_DISABLE 及 BATT_TEMP / BTB_TEMP / IBAT_OVER 等安全 voter。
 *
 *  C) WARM 温区门槛运行期改写（warm_hook，固定 44.0℃ -> 50.0℃，保留原厂 51.0℃+ 过温保护）
 *     - ColorOS 17 拆分架构：动态扫描 oplus_{ufcs,pps}_set_current_temp_normal_range 中唯一的
 *       ldr .. sub #10 .. str 滞回偏移（兼容 Clang 19 指令调度间隔）与 default 回写源偏移，
 *       并辅以 oplus_ufcs_gauge_update_work / oplus_pps_charge_allow_check（精确匹配 nh_off，
 *       避免误命中相邻的 over_high_temp）；
 *     - ColorOS 15/16 合并架构：自动回退扫描 oplus_{ufcs,pps}_monitor_work；
 *     - 写前四重连续值域指纹校验（兼容 C17 normal_high_pre_temp = -EINVAL(-22) 且强校验
 *       over_high > 500 保留原厂过温强杀）；warm_hook=0 或 rmmod 时持锁原子写回原值 440。
 *
 *  D) UFCS ADSP PDO 就绪位死锁自愈（pdo_hook）
 *     跨 C15~C17（含 Clang 19 的 cmp #1; b.eq 与 tbnz #0 编码）零硬编码动态扫描
 *     oplus_chg_adsp_ufcs_pdo_set，在唯一 return -1（mov w0, #-1）处挂 kprobe：
 *     仅当 USB 在线、未置 exit_flag 且 ufcs_power_ready 确为 0 时复位为 1。
 */
#include <linux/atomic.h>
#include <linux/irqflags.h>
#include <linux/kernel.h>
#include <linux/kprobes.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/types.h>

/* 手写 itoa：只读参数的格式化，最小化外部符号依赖 */
static int int_str(char *buf, int v)
{
	char rev[12];
	unsigned int u;
	int n = 0, r = 0, i;

	if (v < 0) {
		buf[n++] = '-';
		u = 0U - (unsigned int)v;
	} else {
		u = (unsigned int)v;
	}

	if (u == 0U) {
		buf[n++] = '0';
		return n;
	}

	while (u > 0U) {
		rev[r++] = '0' + (u % 10U);
		u /= 10U;
	}
	for (i = r - 1; i >= 0; i--)
		buf[n++] = rev[i];

	return n;
}

static void puc_restore_all(void);
static bool cvchg_exiting;
static atomic_t puc_lockv = ATOMIC_INIT(0);
static atomic_t warm_lockv = ATOMIC_INIT(0);

static inline void puc_lock(unsigned long *flags)
{
	local_irq_save(*flags);
	while (atomic_cmpxchg_acquire(&puc_lockv, 0, 1) != 0)
		cpu_relax();
}

static inline void puc_unlock(unsigned long flags)
{
	atomic_set_release(&puc_lockv, 0);
	local_irq_restore(flags);
}

static inline void warm_lock(unsigned long *flags)
{
	local_irq_save(*flags);
	while (atomic_cmpxchg_acquire(&warm_lockv, 0, 1) != 0)
		cpu_relax();
}

static inline void warm_unlock(unsigned long flags)
{
	atomic_set_release(&warm_lockv, 0);
	local_irq_restore(flags);
}

/* ============================================================================
 * 钩子 B：满充投票屏蔽（full_hook）
 * ==========================================================================*/
static bool full_hook;
module_param(full_hook, bool, 0644);
MODULE_PARM_DESC(full_hook, "1 = suppress CHG_FULL / CHG_FULL_COOL / CHG_FULL_WARM on PPS/UFCS votables (default 0)");

static bool full_debug;
module_param(full_debug, bool, 0644);
MODULE_PARM_DESC(full_debug, "1 = verbose kmsg for full_hook");

static atomic_t full_seen    = ATOMIC_INIT(0);
static atomic_t full_blocked = ATOMIC_INIT(0);

#define KADDR_MIN 0xffff000000000000UL
#define KADDR_MAX ((unsigned long)-4095UL)

static inline bool kaddr_valid(unsigned long p)
{
	return p >= KADDR_MIN && p < KADDR_MAX;
}

static bool kname_eq(const char *p, const char *lit, int len)
{
	int i;
	char c;

	if (!kaddr_valid((unsigned long)p))
		return false;
	for (i = 0; i < len; i++) {
		c = READ_ONCE(p[i]);
		if (c != lit[i])
			return false;
	}
	return true;
}

static int puc_rd(void *dst, const void *src, size_t n);
static unsigned long puc_rd_u64(const void *src);
static u32 puc_rd_u32(const void *src);

static bool vote_target_votable(unsigned long votable)
{
	unsigned long name_ptr;

	if (!kaddr_valid(votable) || (votable & 7))
		return false;
	/* votable->name 在 +0x0（已通过 oplus_chg_v2 votable_name() 实机反汇编验证） */
	name_ptr = puc_rd_u64((const void *)votable);
	if (!kaddr_valid(name_ptr))
		return false;
	return kname_eq((const char *)name_ptr, "PPS_DISABLE", 12) ||
	       kname_eq((const char *)name_ptr, "PPS_NOT_ALLOW", 14) ||
	       kname_eq((const char *)name_ptr, "UFCS_DISABLE", 13) ||
	       kname_eq((const char *)name_ptr, "UFCS_NOT_ALLOW", 15);
}

static int vote_pre(struct kprobe *kp, struct pt_regs *regs)
{
	const char *client = (const char *)regs->regs[1];
	unsigned long votable = (unsigned long)regs->regs[0];

	if (!READ_ONCE(full_hook))
		return 0;

	atomic_inc(&full_seen);

	if (kname_eq(client, "CHG_FULL_VOTER", 15)) {
		if (((u32)regs->regs[2] & 1u) && vote_target_votable(votable)) {
			regs->regs[2] = 0;
			atomic_inc(&full_blocked);
			if (READ_ONCE(full_debug))
				pr_info("cvchg: block CHG_FULL_VOTER (en->0)\n");
		}
		return 0;
	}

	if (kname_eq(client, "CHG_FULL_COOL_VOTER", 20)) {
		if (((u32)regs->regs[2] & 1u) && vote_target_votable(votable)) {
			regs->regs[2] = 0;
			regs->regs[3] = 0;
			atomic_inc(&full_blocked);
			if (READ_ONCE(full_debug))
				pr_info("cvchg: block CHG_FULL_COOL_VOTER (en->0 val->0)\n");
		}
		return 0;
	}

	if (kname_eq(client, "CHG_FULL_WARM_VOTER", 20)) {
		if (((u32)regs->regs[2] & 1u) && vote_target_votable(votable)) {
			regs->regs[2] = 0;
			regs->regs[3] = 0;
			atomic_inc(&full_blocked);
			if (READ_ONCE(full_debug))
				pr_info("cvchg: block CHG_FULL_WARM_VOTER (en->0 val->0)\n");
		}
	}
	return 0;
}

static struct kprobe vote_kp = {
	.symbol_name = "vote",
	.pre_handler = vote_pre,
};

static bool vote_kp_ok;

static int full_stat_get(char *buf, const struct kernel_param *kp)
{
	int n = 0;

	n += int_str(buf + n, atomic_read(&full_seen));
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&full_blocked));
	buf[n++] = ' ';
	n += int_str(buf + n, vote_kp_ok ? 1 : 0);
	buf[n++] = '\n';
	return n;
}

static const struct kernel_param_ops full_stat_ops = { .get = full_stat_get };
module_param_cb(full_stat, &full_stat_ops, NULL, 0444);
MODULE_PARM_DESC(full_stat, "read: vote_seen blocked kprobe_ok");

/* ============================================================================
 * 钩子 A：PPS/UFCS 阶梯表运行期改写（ladder_hook）
 * ==========================================================================*/
static int puc_hook_set(const char *val, const struct kernel_param *kp);
static int puc_hook_get(char *buf, const struct kernel_param *kp);
static const struct kernel_param_ops puc_hook_ops = { .set = puc_hook_set, .get = puc_hook_get };
static int ladder_hook;
module_param_cb(ladder_hook, &puc_hook_ops, &ladder_hook, 0644);
MODULE_PARM_DESC(ladder_hook, "1 = allow last-row target_vbat rewrite; 0 = disable and restore (default 0)");

/* 默认 4545mV（适配一加 15 硅碳 7300mAh 电芯 4600mV HW OV 安全边界；用户态按 DT 动态同步） */
static int ladder_vbat = 4545;

static int ladder_vbat_set(const char *val, const struct kernel_param *kp)
{
	int v = 0, ret = kstrtoint(val, 0, &v);
	unsigned long flags;

	if (ret)
		return ret;
	if (v < 4400 || v > 4590)
		return -EINVAL;
	puc_lock(&flags);
	if (cvchg_exiting) {
		puc_unlock(flags);
		return -ENODEV;
	}
	WRITE_ONCE(ladder_vbat, v);
	puc_unlock(flags);
	return 0;
}

static int ladder_vbat_get(char *buf, const struct kernel_param *kp)
{
	int n = int_str(buf, READ_ONCE(ladder_vbat));

	buf[n++] = '\n';
	return n;
}

static const struct kernel_param_ops ladder_vbat_ops = {
	.set = ladder_vbat_set,
	.get = ladder_vbat_get,
};
module_param_cb(ladder_vbat, &ladder_vbat_ops, &ladder_vbat, 0644);
MODULE_PARM_DESC(ladder_vbat, "target mV for last level (4400..4590, default 4545)");

static bool ladder_probe;
module_param(ladder_probe, bool, 0644);
MODULE_PARM_DESC(ladder_probe, "1 = log puc_strategy last row (read-only)");

static bool ladder_force;
module_param(ladder_force, bool, 0644);
MODULE_PARM_DESC(ladder_force, "1 = ignore poison and patch anyway (debug only)");

#define PUC_DESC_OFF_DEFAULT  0x448
#define PUC_ROW_SZ            0x14
#define PUC_ROW_VBAT          0x04

static bool puc_entry_ok(u32 insn);
static int warm_fn_insns(unsigned long fn, int max_n);

static unsigned long g_puc_addr;
static int g_desc_off = PUC_DESC_OFF_DEFAULT;
static int g_ladder_src;

static int ladder_dup_delta;
module_param(ladder_dup_delta, int, 0444);
MODULE_PARM_DESC(ladder_dup_delta, "manual dup delta for puc_strategy_get_data (0 = auto anchor, >=0)");

static u32 cv_rd32(unsigned long a)
{
	return puc_rd_u32((const void *)a);
}

static unsigned long cv_adrp_add(unsigned long pc, u32 adrp, u32 add)
{
	long immhi = (long)((adrp >> 5) & 0x7FFFFu);
	long immlo = (long)((adrp >> 29) & 0x3u);
	long imm = (immhi << 2) | immlo;

	if (imm & (1L << 20))
		imm -= (1L << 21);
	imm <<= 12;
	return (pc & ~0xFFFUL) + (unsigned long)imm + (unsigned long)((add >> 10) & 0xFFFu);
}

static unsigned long cv_anchor_desc(unsigned long fn)
{
	u32 w[8];
	int n = warm_fn_insns(fn, 8);
	int i;

	for (i = 0; i < n; i++)
		w[i] = cv_rd32(fn + (unsigned long)i * 4);
	for (i = 0; i + 1 < n; i++) {
		if ((w[i] & 0x9F000000u) != 0x90000000u)
			continue;
		if ((w[i + 1] & 0xFFC00000u) != 0x91000000u)
			continue;
		if ((w[i] & 0x1Fu) != (w[i + 1] & 0x1Fu))
			continue;
		if ((w[i] & 0x1Fu) != ((w[i + 1] >> 5) & 0x1Fu))
			continue;
		return cv_adrp_add(fn + (unsigned long)i * 4, w[i], w[i + 1]);
	}
	return 0;
}

/* 更新寄存器基址位图：记录 mov xRd, x0；遇 bl 清 caller-saved(x0..x18)；遇其它写 xRd 清除该位 */
static void cv_update_base_mask(u32 insn, u32 *mask)
{
	/* bl: 清 caller-saved 寄存器 x0..x18 */
	if ((insn & 0xFC000000u) == 0x94000000u) {
		*mask &= ~0x7FFFFu;
		return;
	}
	/* mov xRd, x0 (orr xRd, xzr, x0) */
	if ((insn & 0xFFFFFFE0u) == 0xAA0003E0u) {
		u32 rd = insn & 0x1Fu;

		if (rd < 31) {
			if (*mask & (1u << 0))
				*mask |= (1u << rd);
			else
				*mask &= ~(1u << rd);
		}
		return;
	}
	/* 常见写入 Rd 的指令（ldr/adrp/add/sub/movz/movn/orr-reg）若改写已知别名则清除 */
	if ((insn & 0xFFC00000u) == 0xF9400000u ||
	    (insn & 0xFFC00000u) == 0xB9400000u ||
	    (insn & 0x9F000000u) == 0x90000000u ||
	    (insn & 0x7F800000u) == 0x11000000u ||
	    (insn & 0x7F800000u) == 0x51000000u ||
	    (insn & 0x7F800000u) == 0x52800000u) {
		u32 rd = insn & 0x1Fu;

		if (rd < 31)
			*mask &= ~(1u << rd);
	}
}

/* 在 get_data 入口（不越函数边界，上限 64 条指令）内找 ldr Xt,[base,#o1] + ldr Wt,[base,#o1+8] */
static bool cv_fingerprint(unsigned long fn, int *desc_off)
{
	u32 w[64];
	u32 base_mask = 1u << 0;
	int n = warm_fn_insns(fn, 64);
	int i, j;

	if (n < 12)
		return false;
	for (i = 0; i < n; i++)
		w[i] = cv_rd32(fn + (unsigned long)i * 4);
	for (i = 0; i < n; i++) {
		int o1;
		u32 rn1;

		if ((w[i] & 0xFFC00000u) == 0xF9400000u) {
			rn1 = (w[i] >> 5) & 0x1Fu;
			if (base_mask & (1u << rn1)) {
				o1 = (int)(((w[i] >> 10) & 0xFFFu) * 8);
				if (o1 >= 0x200 && o1 <= 0x800) {
					u32 inner_mask = base_mask;

					cv_update_base_mask(w[i], &inner_mask);
					for (j = i + 1; j < n; j++) {
						if ((w[j] & 0xFFC00000u) == 0xB9400000u) {
							u32 rn2 = (w[j] >> 5) & 0x1Fu;
							int o2 = (int)(((w[j] >> 10) & 0xFFFu) * 4);

							if ((inner_mask & (1u << rn2)) && o2 == o1 + 8) {
								*desc_off = o1;
								return true;
							}
						}
						cv_update_base_mask(w[j], &inner_mask);
					}
				}
			}
		}
		cv_update_base_mask(w[i], &base_mask);
	}
	return false;
}

/* 行步长指纹：函数体内（不越函数边界，上限 80 条指令）应出现 movz w?, #0x14 (hw=0, 掩码 0xFFE00000) */
static bool cv_has_stride(unsigned long fn)
{
	int n = warm_fn_insns(fn, 80);
	int i;

	for (i = 0; i < n; i++) {
		u32 w = cv_rd32(fn + (unsigned long)i * 4);

		if ((w & 0xFFE00000u) == 0x52800000u && ((w >> 5) & 0xFFFFu) == 0x14u)
			return true;
	}
	return false;
}

/* 扫描 desc+{0x38,0x40,0x30,0x48}，兼容 ColorOS 15/16(+0x38) 与一加 15 ColorOS 17(+0x40) */
static int cv_resolve_puc(void)
{
	static const unsigned long slots[4] = { 0x38, 0x40, 0x30, 0x48 };
	struct kprobe anchor = { .symbol_name = "puc2_strategy_register" };
	unsigned long an, desc, matched_gd = 0;
	int matched_doff = 0, matches = 0, s;

	if (register_kprobe(&anchor)) {
		pr_err("cvchg: anchor puc2_strategy_register unresolvable\n");
		return -ENOENT;
	}
	an = (unsigned long)anchor.addr;
	unregister_kprobe(&anchor);

	if (!kaddr_valid(an) || (an & 3)) {
		pr_err("cvchg: invalid anchor addr %#lx\n", an);
		return -EINVAL;
	}
	desc = cv_anchor_desc(an);
	if (!kaddr_valid(desc) || (desc & 7)) {
		pr_err("cvchg: anchor desc decode failed %#lx\n", desc);
		return -EINVAL;
	}

	for (s = 0; s < 4; s++) {
		unsigned long gd = puc_rd_u64((const void *)(desc + slots[s]));
		int doff = 0;

		if (!kaddr_valid(gd) || (gd & 3))
			continue;
		if (!puc_entry_ok(cv_rd32(gd)))
			continue;
		if (!cv_fingerprint(gd, &doff))
			continue;
		if (!cv_has_stride(gd))
			continue;
		matched_gd = gd;
		matched_doff = doff;
		matches++;
	}

	if (matches != 1 || !matched_gd) {
		pr_err("cvchg: anchor get_data fingerprint match count=%d (expect 1)\n", matches);
		return -EINVAL;
	}

	g_puc_addr = matched_gd;
	g_desc_off = matched_doff;
	g_ladder_src = 1;
	pr_info("cvchg: anchor ok get_data=%px desc_off=%#x\n",
		(void *)matched_gd, g_desc_off);
	return 0;
}

static atomic_t puc_calls = ATOMIC_INIT(0);
static atomic_t puc_patch = ATOMIC_INIT(0);

#define PUC_MAXROWS   32
#define PUC_MAXSAVE   256

struct puc_save {
	unsigned long addr;
	u32 orig;
	u32 patched;
};
static struct puc_save puc_saved[PUC_MAXSAVE];
static int puc_saved_n;

static atomic_t puc_poisoned = ATOMIC_INIT(0);
static atomic_t puc_skipped = ATOMIC_INIT(0);
static atomic_t puc_skip_reason = ATOMIC_INIT(0);
static bool puc_skip_logged;

static void puc_poison(const char *why)
{
	if (atomic_xchg(&puc_poisoned, 1) == 0)
		pr_err("cvchg: puc disabled (%s) -> fail-closed\n", why);
}

static int puc_skip(int reason, const char *why, u32 num, u32 extra)
{
	atomic_inc(&puc_skipped);
	atomic_set(&puc_skip_reason, reason);
	if (!READ_ONCE(puc_skip_logged)) {
		WRITE_ONCE(puc_skip_logged, true);
		pr_info("cvchg: puc skip curve (%s) num=%u extra=%u\n", why, num, extra);
	}
	return 0;
}

static int ladder_reset_set(const char *val, const struct kernel_param *kp)
{
	int v = 0, ret = kstrtoint(val, 0, &v);

	if (ret)
		return ret;
	if (v) {
		atomic_set(&puc_poisoned, 0);
		pr_info("cvchg: puc poison cleared by user\n");
	}
	return 0;
}

static const struct kernel_param_ops ladder_reset_ops = { .set = ladder_reset_set };
module_param_cb(ladder_reset, &ladder_reset_ops, NULL, 0200);
MODULE_PARM_DESC(ladder_reset, "write 1 to clear poison flag (fail-closed by default)");

static int puc_rd(void *dst, const void *src, size_t n)
{
	u8 *d = (u8 *)dst;
	const u8 *s = (const u8 *)src;
	size_t i;

	for (i = 0; i < n; i++)
		d[i] = READ_ONCE(s[i]);
	return 0;
}

/* 对齐 64/32 位地址直接使用单指令原子 READ_ONCE，杜绝多核并发更新指针/温度时的撕裂读 */
static unsigned long puc_rd_u64(const void *src)
{
	if (((unsigned long)src & 7UL) == 0)
		return READ_ONCE(*(const unsigned long *)src);
	{
		unsigned long v = 0;

		puc_rd(&v, src, sizeof(v));
		return v;
	}
}

static u32 puc_rd_u32(const void *src)
{
	if (((unsigned long)src & 3UL) == 0)
		return READ_ONCE(*(const u32 *)src);
	{
		u32 v = 0;

		puc_rd(&v, src, sizeof(v));
		return v;
	}
}

static bool puc_save_orig_locked(unsigned long addr, u32 orig, u32 patched)
{
	int i;

	for (i = 0; i < puc_saved_n && i < PUC_MAXSAVE; i++) {
		if (puc_saved[i].addr == addr) {
			puc_saved[i].patched = patched;
			return true;
		}
	}
	if (puc_saved_n >= PUC_MAXSAVE)
		return false;

	puc_saved[puc_saved_n].addr = addr;
	puc_saved[puc_saved_n].orig = orig;
	puc_saved[puc_saved_n].patched = patched;
	puc_saved_n++;
	return true;
}

static void puc_restore_all_locked(int *restored, int *skipped, unsigned long *first_skip)
{
	int i, done = 0, skip = 0;
	unsigned long skip_addr = 0;

	for (i = 0; i < puc_saved_n && i < PUC_MAXSAVE; i++) {
		if (!puc_saved[i].addr)
			continue;
		if (puc_rd_u32((const void *)puc_saved[i].addr) != puc_saved[i].patched) {
			if (!skip_addr)
				skip_addr = puc_saved[i].addr;
			skip++;
			puc_saved[i].addr = 0;
			continue;
		}
		WRITE_ONCE(*(u32 *)puc_saved[i].addr, puc_saved[i].orig);
		puc_saved[i].addr = 0;
		done++;
	}
	puc_saved_n = 0;
	*restored = done;
	*skipped = skip;
	*first_skip = skip_addr;
}

static void puc_restore_log(int done, int skip, unsigned long first_skip)
{
	if (skip)
		pr_warn("cvchg: restore skipped %d row(s) (value changed, first=%px)\n",
			skip, (void *)first_skip);
	if (done)
		pr_info("cvchg: ladder table restored (%d rows)\n", done);
}

static void puc_restore_all(void)
{
	int done = 0, skip = 0;
	unsigned long flags, first_skip = 0;

	puc_lock(&flags);
	puc_restore_all_locked(&done, &skip, &first_skip);
	puc_unlock(flags);
	puc_restore_log(done, skip, first_skip);
}

static int puc_hook_set(const char *val, const struct kernel_param *kp)
{
	int v = 0, ret = kstrtoint(val, 0, &v);
	int done = 0, skip = 0;
	unsigned long flags, first_skip = 0;

	if (ret)
		return ret;
	if (v) {
		puc_lock(&flags);
		if (cvchg_exiting) {
			puc_unlock(flags);
			return -ENODEV;
		}
		WRITE_ONCE(ladder_hook, 1);
		puc_unlock(flags);
	} else {
		puc_lock(&flags);
		WRITE_ONCE(ladder_hook, 0);
		puc_restore_all_locked(&done, &skip, &first_skip);
		puc_unlock(flags);
		puc_restore_log(done, skip, first_skip);
	}
	return 0;
}

static int puc_hook_get(char *buf, const struct kernel_param *kp)
{
	int n = int_str(buf, READ_ONCE(ladder_hook));

	buf[n++] = '\n';
	return n;
}

static int puc_pre(struct kprobe *kp, struct pt_regs *regs)
{
	unsigned long puc = (unsigned long)regs->regs[0];
	unsigned long desc, rows;
	u32 num, prev_vbat = 0, row[5];
	int want, i;

	if (!READ_ONCE(ladder_hook) || !kaddr_valid(puc) || (puc & 7))
		return 0;

	atomic_inc(&puc_calls);

	if (atomic_read(&puc_poisoned) && !READ_ONCE(ladder_force))
		return 0;

	desc = puc_rd_u64((const void *)(puc + (unsigned long)g_desc_off));
	if (!kaddr_valid(desc) || (desc & 7))
		return puc_skip(1, "curve_desc ptr", 0, (u32)desc);
	rows = puc_rd_u64((const void *)desc);
	num  = puc_rd_u32((const void *)(desc + 0x8));
	if (!kaddr_valid(rows) || (rows & 3))
		return puc_skip(2, "rows ptr", num, (u32)rows);
	if (num < 1 || num > PUC_MAXROWS)
		return puc_skip(3, "num out of range", num, PUC_MAXROWS);

	for (i = 0; i < (int)num; i++) {
		puc_rd(row, (const void *)(rows + (unsigned long)i * PUC_ROW_SZ), PUC_ROW_SZ);
		if (row[1] < 3800 || row[1] > 4700 || row[2] > 20000 ||
		    row[0] > 15000 || (row[3] & ~7u))
			return puc_skip(4, "row range", num, row[1]);
		if (i && row[1] < prev_vbat)
			return puc_skip(5, "row order", num, row[1]);
		prev_vbat = row[1];
	}
	if (!(row[3] & 1u))
		return puc_skip(6, "last flag bit0 not set", num, row[3]);

	want = READ_ONCE(ladder_vbat);

	if (READ_ONCE(ladder_probe) && (atomic_read(&puc_calls) % 50) == 0)
		pr_info("cvchg: puc num=%u last=[%u %u %u %u]\n",
			num, row[0], row[1], row[2], row[3]);

	if (row[1] >= 4000 && want >= 4400 && want > (int)row[1] && want <= 4590) {
		unsigned long a = rows + (unsigned long)(num - 1) * PUC_ROW_SZ + PUC_ROW_VBAT;
		unsigned long flags;
		u32 cur_vbat = row[1];
		bool did_patch = false;
		bool table_full = false;

		puc_lock(&flags);
		if (READ_ONCE(ladder_hook) &&
		    (!atomic_read(&puc_poisoned) || READ_ONCE(ladder_force))) {
			cur_vbat = puc_rd_u32((const void *)a);
			if (cur_vbat >= 4000 && want > (int)cur_vbat && want <= 4590) {
				if (puc_save_orig_locked(a, cur_vbat, (u32)want)) {
					WRITE_ONCE(*(u32 *)a, (u32)want);
					did_patch = true;
				} else {
					table_full = true;
				}
			}
		}
		puc_unlock(flags);

		if (table_full)
			puc_poison("save table full");
		if (did_patch) {
			atomic_inc(&puc_patch);
			pr_info("cvchg: puc last row vbat %u -> %d (num=%u)\n",
				cur_vbat, want, num);
		}
	}

	return 0;
}

static bool puc_entry_ok(u32 insn)
{
	switch (insn) {
	case 0xD503233F:
	case 0xD503237F:
	case 0xD503245F:
	case 0xD503249F:
	case 0xD50324DF:
	case 0x910003FD:
		return true;
	default:
		break;
	}
	if ((insn & 0xFFC07FFFu) == 0xA9807BFDu)
		return true;
	if ((insn & 0xFF8003FFu) == 0xD10003FFu)
		return true;
	return false;
}

static struct kprobe puc_kp = {
	.pre_handler = puc_pre,
};

static bool puc_kp_ok;

static int puc_stat_get(char *buf, const struct kernel_param *kp)
{
	int n = 0;

	n += int_str(buf + n, atomic_read(&puc_calls));
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&puc_patch));
	buf[n++] = ' ';
	n += int_str(buf + n, puc_kp_ok ? 1 : 0);
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&puc_poisoned));
	buf[n++] = ' ';
	n += int_str(buf + n, g_ladder_src);
	buf[n++] = ' ';
	n += int_str(buf + n, g_desc_off);
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&puc_skipped));
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&puc_skip_reason));
	buf[n++] = '\n';
	return n;
}

static const struct kernel_param_ops puc_stat_ops = { .get = puc_stat_get };
module_param_cb(puc_stat, &puc_stat_ops, NULL, 0444);
MODULE_PARM_DESC(puc_stat, "read: calls patched kprobe_ok poisoned ladder_src desc_off skipped skip_reason");

/* ============================================================================
 * 钩子 C：WARM 温区门槛运行期可逆改写（warm_hook，固定 44.0℃ -> 50.0℃）
 * ==========================================================================*/
#define WARM_TARGET_TEMP      500
#define WARM_SCAN_MAX_INSNS   4608
#define WARM_SUB10_MAX_INSNS  256
#define WARM_MAX_CANDS        16

enum {
	WARM_SLOT_UFCS = 0,
	WARM_SLOT_PPS  = 1,
	WARM_SLOT_NUM  = 2,
};

struct warm_slot {
	const char *tag;
	unsigned long def_addr;
	unsigned long nh_addr;
	s32 orig_def;
	s32 orig_nh;
	s32 over_high;
	bool captured;
	bool active;
};

static struct warm_slot warm_slots[WARM_SLOT_NUM] = {
	[WARM_SLOT_UFCS] = { .tag = "ufcs" },
	[WARM_SLOT_PPS]  = { .tag = "pps"  },
};

static atomic_t warm_calls   = ATOMIC_INIT(0);
static atomic_t warm_patched = ATOMIC_INIT(0);
static atomic_t warm_skipped = ATOMIC_INIT(0);

static int warm_hook;
static int warm_hook_set(const char *val, const struct kernel_param *kp);
static int warm_hook_get(char *buf, const struct kernel_param *kp);
static const struct kernel_param_ops warm_hook_ops = {
	.set = warm_hook_set,
	.get = warm_hook_get,
};
module_param_cb(warm_hook, &warm_hook_ops, &warm_hook, 0644);
MODULE_PARM_DESC(warm_hook, "1 = raise UFCS/PPS WARM threshold 44.0->50.0C; 0 = restore (default 0)");

static bool warm_debug;
module_param(warm_debug, bool, 0644);
MODULE_PARM_DESC(warm_debug, "1 = verbose kmsg for warm_hook");

static int g_ufcs_mon_nh, g_ufcs_mon_def;
static int g_ufcs_gw_nh,  g_ufcs_gw_def;
static int g_pps_mon_nh,  g_pps_mon_def;
static int g_pps_ac_nh,   g_pps_ac_def;

static bool warm_ufcs_mon_ok, warm_ufcs_gw_ok;
static bool warm_pps_mon_ok,  warm_pps_ac_ok;

static inline bool a64_is_ldr_w(u32 w)   { return (w & 0xFFC00000u) == 0xB9400000u; }
static inline bool a64_is_str_w(u32 w)   { return (w & 0xFFC00000u) == 0xB9000000u; }
static inline bool a64_is_add_wi(u32 w)  { return (w & 0xFFC00000u) == 0x11000000u; }
static inline bool a64_is_sub_wi(u32 w)  { return (w & 0xFFC00000u) == 0x51000000u; }
static inline u32  a64_rd(u32 w)         { return w & 0x1Fu; }
static inline u32  a64_rn(u32 w)         { return (w >> 5) & 0x1Fu; }
static inline u32  a64_imm12(u32 w)      { return (w >> 10) & 0xFFFu; }

static inline bool a64_is_pac_entry(u32 w)
{
	return w == 0xD503233Fu || w == 0xD503237Fu;
}

static u32 warm_scan_base_mask(unsigned long fn, int max_n)
{
	u32 mask = 1u << 0;
	int i, lim = max_n < 24 ? max_n : 24;

	for (i = 0; i < lim; i++) {
		u32 w = cv_rd32(fn + (unsigned long)i * 4);

		if (i > 0 && a64_is_pac_entry(w))
			break;
		if ((w & 0xFFFFFFE0u) == 0xAA0003E0u) {
			u32 rd = w & 0x1Fu;

			if (rd < 31)
				mask |= (1u << rd);
		}
	}
	return mask;
}

static int warm_fn_insns(unsigned long fn, int max_n)
{
	int i;

	for (i = 1; i < max_n; i++) {
		if (a64_is_pac_entry(cv_rd32(fn + (unsigned long)i * 4)))
			return i;
	}
	return max_n;
}

/* 反向追踪函数内向 nh_off 重复回写的 default 源偏移（要求命中 >=2 次且 delta ∈ [0x20, 0x60]） */
static bool warm_trace_def_off(unsigned long fn, int n_insns, u32 base_mask,
			       int nh_off, int *def_out)
{
	int def_offs[WARM_MAX_CANDS], def_cnts[WARM_MAX_CANDS];
	int n_def = 0, best_def = -1, best_cnt = 0;
	int i, j, k;

	for (i = 0; i < n_insns; i++) {
		u32 w = cv_rd32(fn + (unsigned long)i * 4);
		u32 treg, br;
		int low_k;

		if (!a64_is_str_w(w))
			continue;
		br = a64_rn(w);
		if (!(base_mask & (1u << br)) || (int)(a64_imm12(w) * 4) != nh_off)
			continue;
		treg = a64_rd(w);
		low_k = i > 13 ? i - 13 : 0;
		for (k = i - 1; k >= low_k; k--) {
			u32 wk = cv_rd32(fn + (unsigned long)k * 4);

			if (a64_is_ldr_w(wk) && a64_rd(wk) == treg) {
				if (a64_rn(wk) == br) {
					int doff = (int)(a64_imm12(wk) * 4);
					int diff = nh_off - doff;

					if (diff >= 0x20 && diff <= 0x60) {
						bool found = false;

						for (j = 0; j < n_def; j++) {
							if (def_offs[j] == doff) {
								def_cnts[j]++;
								found = true;
								break;
							}
						}
						if (!found && n_def < WARM_MAX_CANDS) {
							def_offs[n_def] = doff;
							def_cnts[n_def] = 1;
							n_def++;
						}
					}
				}
				break;
			}
			if (((wk & 0x7F800000u) == 0x11000000u ||
			     (wk & 0x7F800000u) == 0x51000000u ||
			     (wk & 0x7F800000u) == 0x52800000u) && a64_rd(wk) == treg)
				break;
			if ((wk & 0xFFE0FFE0u) == 0x2A0003E0u && a64_rd(wk) == treg)
				break;
		}
	}

	for (j = 0; j < n_def; j++) {
		if (def_cnts[j] > best_cnt) {
			best_cnt = def_cnts[j];
			best_def = def_offs[j];
		}
	}
	if (best_cnt < 2 || best_def < 0)
		return false;

	*def_out = best_def;
	return true;
}

/* 去重入集：已存在返回 true；溢出返回 false（调用方 fail-closed 拒绝） */
static bool warm_add_uniq(int *arr, int *n, int cap, int val)
{
	int idx;

	for (idx = 0; idx < *n; idx++) {
		if (arr[idx] == val)
			return true;
	}
	if (*n >= cap)
		return false;
	arr[(*n)++] = val;
	return true;
}

/* ColorOS 17 拆分函数扫描：oplus_{ufcs,pps}_set_current_temp_normal_range
 * 兼容 Clang 19 指令调度窗口（ldr ..(<=4).. sub #10 ..(<=4).. str），唯一 sub #10 即 nh_off。 */
static bool warm_scan_normal_range(unsigned long fn, int *nh_out, int *def_out)
{
	int n_insns = warm_fn_insns(fn, 512);
	u32 base_mask = warm_scan_base_mask(fn, n_insns);
	int sub_offs[WARM_MAX_CANDS];
	int n_sub = 0;
	int i, j, k;

	if (n_insns < 32)
		return false;

	for (i = 0; i < n_insns; i++) {
		u32 w0 = cv_rd32(fn + (unsigned long)i * 4);
		u32 br, rt;
		int off, lim_j;

		if (!a64_is_ldr_w(w0))
			continue;
		br = a64_rn(w0);
		if (!(base_mask & (1u << br)))
			continue;
		rt = a64_rd(w0);
		off = (int)(a64_imm12(w0) * 4);
		if (off < 0x100)
			continue;
		lim_j = (i + 5 < n_insns) ? (i + 5) : n_insns;
		for (j = i + 1; j < lim_j; j++) {
			u32 w1 = cv_rd32(fn + (unsigned long)j * 4);
			u32 r2;
			int lim_k;

			if (!a64_is_sub_wi(w1) || a64_rn(w1) != rt || a64_imm12(w1) != 10u)
				continue;
			r2 = a64_rd(w1);
			lim_k = (j + 5 < n_insns) ? (j + 5) : n_insns;
			for (k = j + 1; k < lim_k; k++) {
				u32 w2 = cv_rd32(fn + (unsigned long)k * 4);

				if (a64_is_str_w(w2) && a64_rn(w2) == br &&
				    a64_rd(w2) == r2 && (int)(a64_imm12(w2) * 4) == off) {
					if (!warm_add_uniq(sub_offs, &n_sub, WARM_MAX_CANDS, off))
						return false;
					break;
				}
			}
		}
	}

	if (n_sub != 1 || sub_offs[0] < 0x100)
		return false;

	if (!warm_trace_def_off(fn, n_insns, base_mask, sub_offs[0], def_out))
		return false;

	*nh_out = sub_offs[0];
	return true;
}

/* ColorOS 15/16 合并架构回退扫描：oplus_{ufcs,pps}_monitor_work（需同时命中 +10 与 -10 滞回） */
static bool warm_scan_monitor_work(unsigned long fn, int *nh_out, int *def_out)
{
	int n_insns = warm_fn_insns(fn, WARM_SCAN_MAX_INSNS);
	u32 base_mask = warm_scan_base_mask(fn, n_insns);
	int add_offs[WARM_MAX_CANDS], sub_offs[WARM_MAX_CANDS];
	int n_add = 0, n_sub = 0;
	int nh_off = -1, nh_matches = 0;
	int i, j, k;

	if (n_insns < 32)
		return false;

	for (i = 0; i < n_insns; i++) {
		u32 w0 = cv_rd32(fn + (unsigned long)i * 4);
		u32 br, rt;
		int off, lim_j;

		if (!a64_is_ldr_w(w0))
			continue;
		br = a64_rn(w0);
		if (!(base_mask & (1u << br)))
			continue;
		rt = a64_rd(w0);
		off = (int)(a64_imm12(w0) * 4);
		if (off < 0x100)
			continue;
		lim_j = (i + 5 < n_insns) ? (i + 5) : n_insns;
		for (j = i + 1; j < lim_j; j++) {
			u32 w1 = cv_rd32(fn + (unsigned long)j * 4);
			bool is_add = a64_is_add_wi(w1) && a64_rn(w1) == rt && a64_imm12(w1) == 10u;
			bool is_sub = a64_is_sub_wi(w1) && a64_rn(w1) == rt && a64_imm12(w1) == 10u;
			u32 r2;
			int lim_k;

			if (!is_add && !is_sub)
				continue;
			r2 = a64_rd(w1);
			lim_k = (j + 5 < n_insns) ? (j + 5) : n_insns;
			for (k = j + 1; k < lim_k; k++) {
				u32 w2 = cv_rd32(fn + (unsigned long)k * 4);

				if (a64_is_str_w(w2) && a64_rn(w2) == br &&
				    a64_rd(w2) == r2 && (int)(a64_imm12(w2) * 4) == off) {
					if (is_add && !warm_add_uniq(add_offs, &n_add, WARM_MAX_CANDS, off))
						return false;
					if (is_sub && !warm_add_uniq(sub_offs, &n_sub, WARM_MAX_CANDS, off))
						return false;
					break;
				}
			}
		}
	}

	for (i = 0; i < n_add; i++) {
		for (j = 0; j < n_sub; j++) {
			if (sub_offs[j] == add_offs[i]) {
				nh_off = add_offs[i];
				nh_matches++;
				break;
			}
		}
	}
	if (nh_matches != 1 || nh_off < 0x100)
		return false;

	if (!warm_trace_def_off(fn, n_insns, base_mask, nh_off, def_out))
		return false;

	*nh_out = nh_off;
	return true;
}

/* 辅助函数 sub #10 扫描：want_off > 0 时精确匹配该偏移（防止误选相邻的 over_high_temp） */
static bool warm_scan_sub10(unsigned long fn, int want_off, int *nh_out)
{
	int n_insns = warm_fn_insns(fn, WARM_SUB10_MAX_INSNS);
	u32 base_mask = warm_scan_base_mask(fn, n_insns);
	int best = -1;
	int i, j;

	if (n_insns < 16)
		return false;

	for (i = 0; i < n_insns; i++) {
		u32 w0 = cv_rd32(fn + (unsigned long)i * 4);
		u32 rt;
		int off, lim_j;

		if (!a64_is_ldr_w(w0))
			continue;
		if (!(base_mask & (1u << a64_rn(w0))))
			continue;
		rt = a64_rd(w0);
		off = (int)(a64_imm12(w0) * 4);
		if (off < 0x100)
			continue;
		lim_j = (i + 4 < n_insns) ? (i + 4) : n_insns;
		for (j = i + 1; j < lim_j; j++) {
			u32 w1 = cv_rd32(fn + (unsigned long)j * 4);

			if (a64_is_sub_wi(w1) && a64_imm12(w1) == 10u && a64_rn(w1) == rt) {
				if (want_off > 0) {
					if (off == want_off) {
						*nh_out = want_off;
						return true;
					}
				} else if (off > best) {
					best = off;
				}
				break;
			}
		}
	}
	if (want_off > 0 || best < 0x100)
		return false;
	*nh_out = best;
	return true;
}

/* 写前四重连续内存值域校验并写 500（兼容 C17 normal_high_pre_temp = -22，强校验 over_high > 500） */
static int warm_apply_slot_locked(struct warm_slot *s, unsigned long def_a,
				  unsigned long nh_a, s32 *out_lo, s32 *out_hi, s32 *out_def)
{
	s32 v_lo, v_nh, v_hi, v_def;
	bool lo_ok;

	if (!s->captured) {
		v_lo  = (s32)puc_rd_u32((const void *)(nh_a - 4));
		v_nh  = (s32)puc_rd_u32((const void *)nh_a);
		v_hi  = (s32)puc_rd_u32((const void *)(nh_a + 4));
		v_def = (s32)puc_rd_u32((const void *)def_a);

		/* C15~C16: nh-4 为 normal_low_temp (350); C17: nh-4 为 normal_high_pre_temp (-EINVAL=-22 或 250..440) */
		lo_ok = (v_lo == -22) || (v_lo >= 250 && v_lo <= 440 && v_lo < v_def);
		if (!lo_ok ||
		    v_nh < 400 || v_nh > 480 ||
		    v_hi < 480 || v_hi > 560 || v_hi <= WARM_TARGET_TEMP ||
		    v_def < 410 || v_def > 470 ||
		    !(v_def < v_hi)) {
			return -1;
		}
		s->def_addr  = def_a;
		s->nh_addr   = nh_a;
		s->orig_def  = v_def;
		s->orig_nh   = v_nh;
		s->over_high = v_hi;
		s->captured  = true;
		*out_lo = v_lo;
		*out_hi = v_hi;
		*out_def = v_def;
	} else {
		if (s->def_addr != def_a || s->nh_addr != nh_a)
			return -2;
		*out_lo = (s32)puc_rd_u32((const void *)(s->nh_addr - 4));
		*out_hi = s->over_high;
		*out_def = s->orig_def;
	}

	if (!s->active) {
		WRITE_ONCE(*(s32 *)s->def_addr, WARM_TARGET_TEMP);
		WRITE_ONCE(*(s32 *)s->nh_addr, WARM_TARGET_TEMP);
		s->active = true;
		return 1;
	}
	if ((s32)puc_rd_u32((const void *)s->def_addr) != WARM_TARGET_TEMP)
		WRITE_ONCE(*(s32 *)s->def_addr, WARM_TARGET_TEMP);
	return 0;
}

static void warm_restore_all_locked(int *restored, int *skipped, bool clear_cap)
{
	int i, done = 0, skip = 0;

	for (i = 0; i < WARM_SLOT_NUM; i++) {
		struct warm_slot *s = &warm_slots[i];
		s32 cur_def, cur_nh;
		bool restored_any = false;

		if (!s->captured)
			continue;
		if (s->active) {
			cur_def = (s32)puc_rd_u32((const void *)s->def_addr);
			cur_nh  = (s32)puc_rd_u32((const void *)s->nh_addr);
			/* 独立校验：只要 def 仍为 500 必须还原，杜绝 nh 滞回偏移导致 def=500 永久残留 */
			if (cur_def == WARM_TARGET_TEMP) {
				WRITE_ONCE(*(s32 *)s->def_addr, s->orig_def);
				restored_any = true;
			}
			if (cur_nh > s->orig_def && cur_nh <= WARM_TARGET_TEMP + 20) {
				WRITE_ONCE(*(s32 *)s->nh_addr, s->orig_def);
				restored_any = true;
			}
			if (restored_any)
				done++;
			else
				skip++;
			s->active = false;
		}
		if (clear_cap) {
			s->captured = false;
			s->def_addr = 0;
			s->nh_addr = 0;
		}
	}
	*restored = done;
	*skipped = skip;
}

static void warm_restore_log(int done, int skip)
{
	if (skip)
		pr_warn("cvchg: warm restore skipped %d slot(s) (value changed)\n", skip);
	if (done)
		pr_info("cvchg: warm threshold restored (%d slot(s))\n", done);
}

static void warm_restore_all(bool clear_cap)
{
	int done = 0, skip = 0;
	unsigned long flags;

	warm_lock(&flags);
	warm_restore_all_locked(&done, &skip, clear_cap);
	warm_unlock(flags);
	warm_restore_log(done, skip);
}

static void warm_handle(int slot_idx, unsigned long base, int nh_off, int def_off)
{
	struct warm_slot *s = &warm_slots[slot_idx];
	unsigned long def_a, nh_a, flags;
	s32 v_lo = 0, v_hi = 0, v_def = 0;
	int rc = 0;

	if (!READ_ONCE(warm_hook) || !kaddr_valid(base) || (base & 7))
		return;

	atomic_inc(&warm_calls);

	if (READ_ONCE(s->active) && READ_ONCE(s->captured))
		return;

	def_a = base + (unsigned long)def_off;
	nh_a  = base + (unsigned long)nh_off;
	if (!kaddr_valid(def_a) || (def_a & 3) || !kaddr_valid(nh_a) || (nh_a & 3)) {
		atomic_inc(&warm_skipped);
		return;
	}

	warm_lock(&flags);
	if (READ_ONCE(warm_hook))
		rc = warm_apply_slot_locked(s, def_a, nh_a, &v_lo, &v_hi, &v_def);
	warm_unlock(flags);

	if (rc > 0) {
		atomic_inc(&warm_patched);
		pr_info("cvchg: warm %s patched %d -> %d (lo=%d hi=%d def=%px nh=%px)\n",
			s->tag, v_def, WARM_TARGET_TEMP, v_lo, v_hi,
			(void *)def_a, (void *)nh_a);
	} else if (rc < 0) {
		atomic_inc(&warm_skipped);
		if (READ_ONCE(warm_debug))
			pr_warn("cvchg: warm %s fingerprint skip rc=%d\n", s->tag, rc);
	}
}

static int warm_ufcs_mon_pre(struct kprobe *kp, struct pt_regs *regs)
{
	warm_handle(WARM_SLOT_UFCS, (unsigned long)regs->regs[0], g_ufcs_mon_nh, g_ufcs_mon_def);
	return 0;
}

static int warm_ufcs_gw_pre(struct kprobe *kp, struct pt_regs *regs)
{
	warm_handle(WARM_SLOT_UFCS, (unsigned long)regs->regs[0], g_ufcs_gw_nh, g_ufcs_gw_def);
	return 0;
}

static int warm_pps_mon_pre(struct kprobe *kp, struct pt_regs *regs)
{
	warm_handle(WARM_SLOT_PPS, (unsigned long)regs->regs[0], g_pps_mon_nh, g_pps_mon_def);
	return 0;
}

static int warm_pps_ac_pre(struct kprobe *kp, struct pt_regs *regs)
{
	warm_handle(WARM_SLOT_PPS, (unsigned long)regs->regs[0], g_pps_ac_nh, g_pps_ac_def);
	return 0;
}

static struct kprobe warm_ufcs_mon_kp = {
	.pre_handler = warm_ufcs_mon_pre,
};
static struct kprobe warm_ufcs_gw_kp = {
	.symbol_name = "oplus_ufcs_gauge_update_work",
	.pre_handler = warm_ufcs_gw_pre,
};
static struct kprobe warm_pps_mon_kp = {
	.pre_handler = warm_pps_mon_pre,
};
static struct kprobe warm_pps_ac_kp = {
	.symbol_name = "oplus_pps_charge_allow_check",
	.pre_handler = warm_pps_ac_pre,
};

static int warm_hook_set(const char *val, const struct kernel_param *kp)
{
	int v = 0, ret = kstrtoint(val, 0, &v);
	int i, done = 0, skip = 0, reapplied = 0;
	unsigned long flags;

	if (ret)
		return ret;
	if (v) {
		warm_lock(&flags);
		if (cvchg_exiting) {
			warm_unlock(flags);
			return -ENODEV;
		}
		WRITE_ONCE(warm_hook, 1);
		for (i = 0; i < WARM_SLOT_NUM; i++) {
			struct warm_slot *s = &warm_slots[i];

			if (s->captured && !s->active) {
				s32 cur_def = (s32)puc_rd_u32((const void *)s->def_addr);

				if (cur_def == s->orig_def) {
					WRITE_ONCE(*(s32 *)s->def_addr, WARM_TARGET_TEMP);
					WRITE_ONCE(*(s32 *)s->nh_addr, WARM_TARGET_TEMP);
					s->active = true;
					reapplied++;
				}
			}
		}
		warm_unlock(flags);
		if (reapplied) {
			atomic_add(reapplied, &warm_patched);
			pr_info("cvchg: warm threshold re-applied -> %d (%d slot(s))\n",
				WARM_TARGET_TEMP, reapplied);
		}
	} else {
		warm_lock(&flags);
		WRITE_ONCE(warm_hook, 0);
		warm_restore_all_locked(&done, &skip, false);
		warm_unlock(flags);
		warm_restore_log(done, skip);
	}
	return 0;
}

static int warm_hook_get(char *buf, const struct kernel_param *kp)
{
	int n = int_str(buf, READ_ONCE(warm_hook));

	buf[n++] = '\n';
	return n;
}

static int warm_stat_get(char *buf, const struct kernel_param *kp)
{
	int n = 0;
	int u_ok = (warm_ufcs_mon_ok || warm_ufcs_gw_ok) ? 1 : 0;
	int p_ok = (warm_pps_mon_ok || warm_pps_ac_ok) ? 1 : 0;

	n += int_str(buf + n, u_ok);
	buf[n++] = ' ';
	n += int_str(buf + n, READ_ONCE(warm_slots[WARM_SLOT_UFCS].captured) ? 1 : 0);
	buf[n++] = ' ';
	n += int_str(buf + n, READ_ONCE(warm_slots[WARM_SLOT_UFCS].active) ? 1 : 0);
	buf[n++] = ' ';
	n += int_str(buf + n, READ_ONCE(warm_slots[WARM_SLOT_UFCS].orig_def));
	buf[n++] = ' ';
	n += int_str(buf + n, p_ok);
	buf[n++] = ' ';
	n += int_str(buf + n, READ_ONCE(warm_slots[WARM_SLOT_PPS].captured) ? 1 : 0);
	buf[n++] = ' ';
	n += int_str(buf + n, READ_ONCE(warm_slots[WARM_SLOT_PPS].active) ? 1 : 0);
	buf[n++] = ' ';
	n += int_str(buf + n, READ_ONCE(warm_slots[WARM_SLOT_PPS].orig_def));
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&warm_calls));
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&warm_patched));
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&warm_skipped));
	buf[n++] = '\n';
	return n;
}

static const struct kernel_param_ops warm_stat_ops = { .get = warm_stat_get };
module_param_cb(warm_stat, &warm_stat_ops, NULL, 0444);
MODULE_PARM_DESC(warm_stat, "read: u_ok u_cap u_act u_orig p_ok p_cap p_act p_orig calls patched skipped");

static unsigned long warm_sym_addr(const char *name)
{
	struct kprobe probe = { .symbol_name = name };
	unsigned long a;

	if (register_kprobe(&probe))
		return 0;
	a = (unsigned long)probe.addr;
	unregister_kprobe(&probe);
	if (!kaddr_valid(a) || (a & 3))
		return 0;
	return a;
}

static void __init warm_init_hooks(void)
{
	unsigned long fn_mon, fn_aux;
	int delta;
	bool ufcs_split = false, pps_split = false;

	/* ---- UFCS：优先匹配 C17 拆分函数，再回退 C15/C16 monitor_work ---- */
	fn_mon = warm_sym_addr("oplus_ufcs_set_current_temp_normal_range");
	if (fn_mon && warm_scan_normal_range(fn_mon, &g_ufcs_mon_nh, &g_ufcs_mon_def)) {
		warm_ufcs_mon_kp.symbol_name = "oplus_ufcs_set_current_temp_normal_range";
		ufcs_split = true;
	} else {
		fn_mon = warm_sym_addr("oplus_ufcs_monitor_work");
		if (fn_mon && warm_scan_monitor_work(fn_mon, &g_ufcs_mon_nh, &g_ufcs_mon_def))
			warm_ufcs_mon_kp.symbol_name = "oplus_ufcs_monitor_work";
		else
			fn_mon = 0;
	}
	if (fn_mon) {
		delta = g_ufcs_mon_nh - g_ufcs_mon_def;
		if (register_kprobe(&warm_ufcs_mon_kp) == 0) {
			warm_ufcs_mon_ok = true;
			pr_info("cvchg: warm ufcs_mon @ %px (%s nh=%#x def=%#x delta=%#x)\n",
				warm_ufcs_mon_kp.addr, ufcs_split ? "normal_range" : "monitor_work",
				g_ufcs_mon_nh, g_ufcs_mon_def, delta);
			fn_aux = warm_sym_addr("oplus_ufcs_gauge_update_work");
			if (fn_aux && warm_scan_sub10(fn_aux, 0, &g_ufcs_gw_nh) && g_ufcs_gw_nh > delta) {
				g_ufcs_gw_def = g_ufcs_gw_nh - delta;
				if (register_kprobe(&warm_ufcs_gw_kp) == 0) {
					warm_ufcs_gw_ok = true;
					pr_info("cvchg: warm ufcs_gw  @ %px (nh=%#x def=%#x)\n",
						warm_ufcs_gw_kp.addr, g_ufcs_gw_nh, g_ufcs_gw_def);
				}
			}
		}
	} else {
		pr_warn("cvchg: warm ufcs fingerprint not matched, skipping UFCS WARM hook\n");
	}

	/* ---- PPS：优先匹配 C17 拆分函数，再回退 C15/C16 monitor_work ---- */
	fn_mon = warm_sym_addr("oplus_pps_set_current_temp_normal_range");
	if (fn_mon && warm_scan_normal_range(fn_mon, &g_pps_mon_nh, &g_pps_mon_def)) {
		warm_pps_mon_kp.symbol_name = "oplus_pps_set_current_temp_normal_range";
		pps_split = true;
	} else {
		fn_mon = warm_sym_addr("oplus_pps_monitor_work");
		if (fn_mon && warm_scan_monitor_work(fn_mon, &g_pps_mon_nh, &g_pps_mon_def))
			warm_pps_mon_kp.symbol_name = "oplus_pps_monitor_work";
		else
			fn_mon = 0;
	}
	if (fn_mon) {
		delta = g_pps_mon_nh - g_pps_mon_def;
		if (register_kprobe(&warm_pps_mon_kp) == 0) {
			warm_pps_mon_ok = true;
			pr_info("cvchg: warm pps_mon  @ %px (%s nh=%#x def=%#x delta=%#x)\n",
				warm_pps_mon_kp.addr, pps_split ? "normal_range" : "monitor_work",
				g_pps_mon_nh, g_pps_mon_def, delta);
			fn_aux = warm_sym_addr("oplus_pps_charge_allow_check");
			/* C17 下 normal_range 与 charge_allow_check 入参同为 chip，精确匹配 g_pps_mon_nh 避开 over_high_temp */
			if (fn_aux && warm_scan_sub10(fn_aux, pps_split ? g_pps_mon_nh : 0, &g_pps_ac_nh) &&
			    g_pps_ac_nh > delta) {
				g_pps_ac_def = g_pps_ac_nh - delta;
				if (register_kprobe(&warm_pps_ac_kp) == 0) {
					warm_pps_ac_ok = true;
					pr_info("cvchg: warm pps_ac   @ %px (nh=%#x def=%#x)\n",
						warm_pps_ac_kp.addr, g_pps_ac_nh, g_pps_ac_def);
				}
			}
		}
	} else {
		pr_warn("cvchg: warm pps fingerprint not matched, skipping PPS WARM hook\n");
	}
}

/* ============================================================================
 * 钩子 D：UFCS ADSP ufcs_power_ready 超时死锁自愈（pdo_hook，兼容 Clang 18/19）
 * ==========================================================================*/
#define PDO_SCAN_MAX_INSNS    512
#define A64_MOV_W0_WZR        0x2A1F03E0u
#define A64_MOV_W0_NEG1       0x12800000u
#define A64_MOV_W0_20         0x52800280u

static bool pdo_hook;
module_param(pdo_hook, bool, 0644);
MODULE_PARM_DESC(pdo_hook, "1 = recover bcdev->ufcs_power_ready after 740ms timeout (default 0)");

static bool pdo_debug;
module_param(pdo_debug, bool, 0644);
MODULE_PARM_DESC(pdo_debug, "1 = verbose kmsg for pdo_hook");

static bool pdo_kp_ok;
static int g_pdo_err_off;
static int g_pdo_ready_rn;
static int g_pdo_ready_imm;
static int g_pdo_online_rn;
static int g_pdo_online_off;
static bool g_pdo_has_exit;
static int g_pdo_exit_imm;

static atomic_t pdo_hits      = ATOMIC_INIT(0);
static atomic_t pdo_recovered = ATOMIC_INIT(0);
static atomic_t pdo_skipped   = ATOMIC_INIT(0);

static inline bool a64_is_ldrb_uimm(u32 w)     { return (w & 0xFFC00000u) == 0x39400000u; }
static inline bool a64_is_strb_wzr_uimm(u32 w) { return (w & 0xFFC0001Fu) == 0x3900001Fu; }
static inline bool a64_is_cbz_w(u32 w)         { return (w & 0xFF000000u) == 0x34000000u; }
static inline bool a64_is_cbnz_w(u32 w)        { return (w & 0xFF000000u) == 0x35000000u; }
static inline bool a64_is_tbnz_w0(u32 w)       { return (w & 0xFFF80000u) == 0x37000000u; }
static inline bool a64_is_cmp_wi1(u32 w)       { return (w & 0xFFFFFC1Fu) == 0x7100041Fu; }
static inline bool a64_is_beq(u32 w)           { return (w & 0xFF00001Fu) == 0x54000000u; }

static bool pdo_scan_adsp_ufcs_pdo_set(unsigned long fn)
{
	int n_insns = warm_fn_insns(fn, PDO_SCAN_MAX_INSNS);
	int strb_cnt = 0, err_cnt = 0, loop_cnt = 0;
	int ready_rn = -1, ready_imm = -1;
	int online_rn = -1, online_off = -1;
	int err_off = -1, loop_idx = -1;
	bool has_exit = false;
	int exit_imm = -1;
	int i;

	if (n_insns < 64)
		return false;

	for (i = 0; i < n_insns; i++) {
		u32 w = cv_rd32(fn + (unsigned long)i * 4);

		if (i >= 1 && cv_rd32(fn + (unsigned long)(i - 1) * 4) == A64_MOV_W0_WZR &&
		    a64_is_strb_wzr_uimm(w)) {
			ready_rn = (int)a64_rn(w);
			ready_imm = (int)a64_imm12(w);
			strb_cnt++;
		}
		if (w == A64_MOV_W0_NEG1) {
			err_off = i * 4;
			err_cnt++;
		}
	}

	if (strb_cnt != 1 || err_cnt != 1 || ready_rn < 19 || ready_rn > 28 || err_off <= 0)
		return false;

	for (i = 4; i < n_insns; i++) {
		u32 w = cv_rd32(fn + (unsigned long)i * 4);
		u32 w_cbz, w_ldr, w_m3, w_m4;
		int ready_idx = -1;

		if (w != A64_MOV_W0_20)
			continue;
		w_cbz = cv_rd32(fn + (unsigned long)(i - 1) * 4);
		w_ldr = cv_rd32(fn + (unsigned long)(i - 2) * 4);
		if (!a64_is_cbz_w(w_cbz) || !a64_is_ldr_w(w_ldr) ||
		    a64_rd(w_cbz) != a64_rd(w_ldr))
			continue;

		w_m3 = cv_rd32(fn + (unsigned long)(i - 3) * 4);
		w_m4 = cv_rd32(fn + (unsigned long)(i - 4) * 4);
		/* 形态 1 (Clang 18): ldrb wR,[xReady,#imm]; cbnz wR */
		if (a64_is_cbnz_w(w_m3) && a64_is_ldrb_uimm(w_m4) &&
		    a64_rd(w_m3) == a64_rd(w_m4) &&
		    (int)a64_rn(w_m4) == ready_rn && (int)a64_imm12(w_m4) == ready_imm) {
			ready_idx = i - 4;
		} else if (i >= 5) {
			/* 形态 2 (Clang 19 / ColorOS 17): ldrb wR,[xReady,#imm]; cmp wR,#1; b.eq */
			u32 w_m5 = cv_rd32(fn + (unsigned long)(i - 5) * 4);

			if (a64_is_beq(w_m3) && a64_is_cmp_wi1(w_m4) && a64_is_ldrb_uimm(w_m5) &&
			    a64_rn(w_m4) == a64_rd(w_m5) &&
			    (int)a64_rn(w_m5) == ready_rn && (int)a64_imm12(w_m5) == ready_imm)
				ready_idx = i - 5;
		}
		if (ready_idx < 0)
			continue;

		online_rn = (int)a64_rn(w_ldr);
		online_off = (int)(a64_imm12(w_ldr) * 4);
		if (online_rn < 19 || online_rn > 28 || online_off < 0x100)
			continue;

		has_exit = false;
		exit_imm = -1;
		if (ready_idx >= 2) {
			u32 w_eb = cv_rd32(fn + (unsigned long)(ready_idx - 1) * 4);
			u32 w_el = cv_rd32(fn + (unsigned long)(ready_idx - 2) * 4);

			if ((a64_is_cbnz_w(w_eb) || a64_is_tbnz_w0(w_eb)) &&
			    a64_is_ldrb_uimm(w_el) &&
			    a64_rd(w_eb) == a64_rd(w_el) &&
			    (int)a64_rn(w_el) == ready_rn) {
				int ex = (int)a64_imm12(w_el);

				if (ex > ready_imm && ex - ready_imm <= 16) {
					has_exit = true;
					exit_imm = ex;
				}
			}
		}
		loop_idx = i;
		loop_cnt++;
	}

	if (loop_cnt != 1 || loop_idx < 0 || err_off <= loop_idx * 4)
		return false;

	g_pdo_err_off    = err_off;
	g_pdo_ready_rn   = ready_rn;
	g_pdo_ready_imm  = ready_imm;
	g_pdo_online_rn  = online_rn;
	g_pdo_online_off = online_off;
	g_pdo_has_exit   = has_exit;
	g_pdo_exit_imm   = exit_imm;
	return true;
}

static int pdo_err_pre(struct kprobe *kp, struct pt_regs *regs)
{
	unsigned long ready_base, online_base, ready_addr, online_addr, exit_addr;
	u32 online_val = 0;
	u8 ready_val = 1, exit_val = 0;
	int rec;

	if (!READ_ONCE(pdo_hook))
		return 0;

	atomic_inc(&pdo_hits);

	ready_base  = (unsigned long)regs->regs[g_pdo_ready_rn];
	online_base = (unsigned long)regs->regs[g_pdo_online_rn];
	if (!kaddr_valid(ready_base) || !kaddr_valid(online_base) || (online_base & 3)) {
		atomic_inc(&pdo_skipped);
		return 0;
	}

	ready_addr  = ready_base + (unsigned long)g_pdo_ready_imm;
	online_addr = online_base + (unsigned long)g_pdo_online_off;
	if (!kaddr_valid(ready_addr) || !kaddr_valid(online_addr) || (online_addr & 3)) {
		atomic_inc(&pdo_skipped);
		return 0;
	}

	online_val = puc_rd_u32((const void *)online_addr);
	if (online_val == 0) {
		atomic_inc(&pdo_skipped);
		return 0;
	}

	puc_rd(&ready_val, (const void *)ready_addr, 1);
	if (ready_val != 0) {
		atomic_inc(&pdo_skipped);
		return 0;
	}

	if (g_pdo_has_exit) {
		exit_addr = ready_base + (unsigned long)g_pdo_exit_imm;
		if (!kaddr_valid(exit_addr)) {
			atomic_inc(&pdo_skipped);
			return 0;
		}
		puc_rd(&exit_val, (const void *)exit_addr, 1);
		if (exit_val != 0) {
			atomic_inc(&pdo_skipped);
			return 0;
		}
	}

	WRITE_ONCE(*(u8 *)ready_addr, 1);
	rec = atomic_inc_return(&pdo_recovered);
	if (rec <= 10 || (rec % 10) == 0 || READ_ONCE(pdo_debug))
		pr_info("cvchg: ufcs_power_ready timeout recovered (#%d, online=%u)\n",
			rec, online_val);
	return 0;
}

static struct kprobe pdo_err_kp = {
	.pre_handler = pdo_err_pre,
};

static int pdo_stat_get(char *buf, const struct kernel_param *kp)
{
	int n = 0;

	n += int_str(buf + n, pdo_kp_ok ? 1 : 0);
	buf[n++] = ' ';
	n += int_str(buf + n, g_pdo_err_off);
	buf[n++] = ' ';
	n += int_str(buf + n, g_pdo_ready_rn);
	buf[n++] = ' ';
	n += int_str(buf + n, g_pdo_ready_imm);
	buf[n++] = ' ';
	n += int_str(buf + n, g_pdo_online_off);
	buf[n++] = ' ';
	n += int_str(buf + n, g_pdo_has_exit ? 1 : 0);
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&pdo_hits));
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&pdo_recovered));
	buf[n++] = ' ';
	n += int_str(buf + n, atomic_read(&pdo_skipped));
	buf[n++] = '\n';
	return n;
}

static const struct kernel_param_ops pdo_stat_ops = { .get = pdo_stat_get };
module_param_cb(pdo_stat, &pdo_stat_ops, NULL, 0444);
MODULE_PARM_DESC(pdo_stat, "read: ok err_off ready_rn ready_imm online_off has_exit hits recovered skipped");

static void __init pdo_init_hook(void)
{
	unsigned long fn = warm_sym_addr("oplus_chg_adsp_ufcs_pdo_set");
	int ret;

	if (!fn || !pdo_scan_adsp_ufcs_pdo_set(fn)) {
		pr_warn("cvchg: pdo fingerprint not matched, skipping ufcs_power_ready recovery hook\n");
		return;
	}
	pdo_err_kp.symbol_name = NULL;
	pdo_err_kp.offset = 0;
	pdo_err_kp.addr = (kprobe_opcode_t *)(fn + (unsigned long)g_pdo_err_off);
	ret = register_kprobe(&pdo_err_kp);
	if (ret == 0) {
		if ((u32)pdo_err_kp.opcode != A64_MOV_W0_NEG1) {
			unregister_kprobe(&pdo_err_kp);
			pr_warn("cvchg: pdo err opcode mismatch (%#x), unregistered\n",
				(u32)pdo_err_kp.opcode);
			return;
		}
		pdo_kp_ok = true;
		pr_info("cvchg: pdo kprobe @ %px (+%#x, ready=x%d+%#x online=x%d+%#x exit=%d)\n",
			pdo_err_kp.addr, g_pdo_err_off,
			g_pdo_ready_rn, g_pdo_ready_imm,
			g_pdo_online_rn, g_pdo_online_off,
			g_pdo_has_exit ? g_pdo_exit_imm : -1);
	} else {
		pr_warn("cvchg: register_kprobe(pdo) -> %d\n", ret);
	}
}

static int __init cvchg_init(void)
{
	int ret;

	if (ladder_dup_delta < 0) {
		pr_err("cvchg: invalid ladder_dup_delta=%d\n", ladder_dup_delta);
		return -EINVAL;
	}

	/* 钩子 A：阶梯末档改写 */
	if (ladder_dup_delta > 0) {
		puc_kp.symbol_name = "puc_strategy_get_data";
		puc_kp.offset = (unsigned int)ladder_dup_delta;
		g_ladder_src = 2;
		pr_warn("cvchg: using manual ladder_dup_delta %#x\n", ladder_dup_delta);
	} else if (cv_resolve_puc() == 0 && g_puc_addr) {
		puc_kp.symbol_name = NULL;
		puc_kp.offset = 0;
		puc_kp.addr = (kprobe_opcode_t *)g_puc_addr;
	} else {
		pr_err("cvchg: puc anchor failed, ladder hook disabled (fail-closed)\n");
		goto puc_skip;
	}

	ret = register_kprobe(&puc_kp);
	if (!ret) {
		puc_kp_ok = true;
		if (!puc_entry_ok((u32)puc_kp.opcode))
			puc_poison("entry prologue mismatch");
		pr_info("cvchg: puc kprobe @ %px (src=%d desc_off=%#x, hook=%d vbat=%d)\n",
			puc_kp.addr, g_ladder_src, g_desc_off, ladder_hook, ladder_vbat);
	} else {
		pr_warn("cvchg: register_kprobe(puc) -> %d\n", ret);
	}
puc_skip:;

	/* 钩子 B：满充票拦截 */
	ret = register_kprobe(&vote_kp);
	if (!ret) {
		vote_kp_ok = true;
		pr_info("cvchg: vote kprobe @ %px (full_hook=%d)\n", vote_kp.addr, full_hook);
	} else {
		pr_warn("cvchg: register_kprobe(vote) -> %d (full_hook unavailable)\n", ret);
	}

	/* 钩子 C：WARM 温区 44.0->50.0℃ 运行期可逆改写 */
	warm_init_hooks();

	/* 钩子 D：UFCS ADSP ufcs_power_ready 超时死锁自愈 */
	pdo_init_hook();

	if (!puc_kp_ok && !vote_kp_ok && !warm_ufcs_mon_ok && !warm_ufcs_gw_ok &&
	    !warm_pps_mon_ok && !warm_pps_ac_ok && !pdo_kp_ok) {
		pr_err("cvchg: no hooks registered, refusing to load (fail-safe)\n");
		return -ENOENT;
	}

	pr_info("cvchg: ready (puc=%d vote=%d warm_ufcs=%d/%d warm_pps=%d/%d pdo=%d) - all hooks default OFF\n",
		puc_kp_ok ? 1 : 0, vote_kp_ok ? 1 : 0,
		warm_ufcs_mon_ok ? 1 : 0, warm_ufcs_gw_ok ? 1 : 0,
		warm_pps_mon_ok ? 1 : 0, warm_pps_ac_ok ? 1 : 0,
		pdo_kp_ok ? 1 : 0);
	return 0;
}

static void __exit cvchg_exit(void)
{
	unsigned long flags;

	/* 先在两把自旋锁下置 exiting 标志并清零钩子开关，彻底杜绝 rmmod 与 sysfs 写入的竞态 */
	puc_lock(&flags);
	cvchg_exiting = true;
	WRITE_ONCE(ladder_hook, 0);
	puc_unlock(flags);

	warm_lock(&flags);
	WRITE_ONCE(warm_hook, 0);
	warm_unlock(flags);

	WRITE_ONCE(full_hook, false);
	WRITE_ONCE(pdo_hook, false);

	if (pdo_kp_ok) {
		unregister_kprobe(&pdo_err_kp);
		pdo_kp_ok = false;
	}
	if (warm_ufcs_mon_ok) {
		unregister_kprobe(&warm_ufcs_mon_kp);
		warm_ufcs_mon_ok = false;
	}
	if (warm_ufcs_gw_ok) {
		unregister_kprobe(&warm_ufcs_gw_kp);
		warm_ufcs_gw_ok = false;
	}
	if (warm_pps_mon_ok) {
		unregister_kprobe(&warm_pps_mon_kp);
		warm_pps_mon_ok = false;
	}
	if (warm_pps_ac_ok) {
		unregister_kprobe(&warm_pps_ac_kp);
		warm_pps_ac_ok = false;
	}
	warm_restore_all(true);

	if (puc_kp_ok) {
		unregister_kprobe(&puc_kp);
		puc_kp_ok = false;
	}
	puc_restore_all();

	if (vote_kp_ok) {
		unregister_kprobe(&vote_kp);
		vote_kp_ok = false;
	}
	pr_info("cvchg: unloaded (full=%d/%d puc=%d/%d warm=%d/%d pdo=%d/%d)\n",
		atomic_read(&full_seen), atomic_read(&full_blocked),
		atomic_read(&puc_calls), atomic_read(&puc_patch),
		atomic_read(&warm_calls), atomic_read(&warm_patched),
		atomic_read(&pdo_hits), atomic_read(&pdo_recovered));
}

module_init(cvchg_init);
module_exit(cvchg_exit);
MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("OnePlus 15/13 CV charge helper: ladder rewrite + full-vote block + WARM 50C rewrite + UFCS PDO recovery");
