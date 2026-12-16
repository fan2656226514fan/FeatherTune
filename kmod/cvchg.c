// SPDX-License-Identifier: GPL-2.0
/*
 * cvchg 内核辅助模块 —— 一加 15 / 一加 13 多协议恒压充电辅助（兼容 ColorOS 15~17 / GKI 6.12）
 *
 * Adapted from aapplle/op13-cvchg (GPL-2.0) for OnePlus 15 (SM8850, ColorOS 17, Linux 6.12 GKI)
 * and FeatherTune v3.2.0 security hardening.
 * Original design & copyright (C) 2025 aapplle <https://github.com/aapplle/op13-cvchg>.
 *
 * 安全加固要点（v3.2.0）：
 *  1) 全部跨模块内存读取均经 copy_from_kernel_nofault()，杜绝裸指针踩未映射页/guard page Panic；
 *  2) 新增 /dev/cvchg_ctl 杂项字符设备死人开关（miscdevice）：守护进程持有 fd 期间控制钩子，
 *     一旦守护进程退出、崩溃或被 SIGKILL，内核 VFS .release() 立即原子归零全部 4 处钩子并还原内存；
 *  3) 钩子 B（full_hook）改为按需动态 register/unregister_kprobe(&vote_kp)，默认关闭时热路径 vote() 零 BRK 开销；
 *  4) 使用内核标准 DEFINE_SPINLOCK / DEFINE_MUTEX 与 atomic_t cvchg_exiting 封堵并发 sysfs/rmmod 竞态；
 *  5) 钩子 D（pdo_hook）增加 loop_idx..err_off 寄存器活跃性校验并将 exit_flag 改为 fail-closed；
 *  6) 关闭钩子时清空缓存地址，消除长期持有旧堆指针的 UAF 隐患；移除全部未用调试参数。
 */
#include <linux/atomic.h>
#include <linux/fs.h>
#include <linux/kernel.h>
#include <linux/kprobes.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/spinlock.h>
#include <linux/types.h>
#include <linux/uaccess.h>

/* 手写 itoa：带缓冲区边界防护，最小化外部符号依赖 */
static int int_str_n(char *buf, int cap, int v)
{
	char rev[12];
	unsigned int u;
	int n = 0, r = 0, i;

	if (cap <= 1)
		return 0;
	if (v < 0) {
		if (n + 1 < cap)
			buf[n++] = '-';
		u = 0U - (unsigned int)v;
	} else {
		u = (unsigned int)v;
	}

	if (u == 0U) {
		if (n + 1 < cap)
			buf[n++] = '0';
		return n;
	}

	while (u > 0U && r < (int)sizeof(rev)) {
		rev[r++] = '0' + (u % 10U);
		u /= 10U;
	}
	for (i = r - 1; i >= 0 && n + 1 < cap; i--)
		buf[n++] = rev[i];

	return n;
}

static int cv_int_get(char *buf, const struct kernel_param *kp)
{
	int v = READ_ONCE(*(const int *)kp->arg);
	int n = int_str_n(buf, PAGE_SIZE - 1, v);

	buf[n++] = '\n';
	return n;
}

#define KADDR_MIN 0xffff000000000000UL
#define KADDR_MAX ((unsigned long)-4095UL)

static inline bool kaddr_range_ok(unsigned long p, size_t n)
{
	if (!n || p < KADDR_MIN || p >= KADDR_MAX)
		return false;
	if (p + n < p || p + n > KADDR_MAX)
		return false;
	return true;
}

static inline bool kaddr_valid(unsigned long p)
{
	return kaddr_range_ok(p, 1);
}

static inline bool cv_rd_safe(void *dst, const void *src, size_t n)
{
	if (!kaddr_range_ok((unsigned long)src, n))
		return false;
	return copy_from_kernel_nofault(dst, src, n) == 0;
}

static inline bool cv_rd_u8(unsigned long addr, u8 *out)
{
	return cv_rd_safe(out, (const void *)addr, sizeof(*out));
}

static inline bool cv_rd_u32(unsigned long addr, u32 *out)
{
	if (addr & 3UL)
		return false;
	return cv_rd_safe(out, (const void *)addr, sizeof(*out));
}

static inline bool cv_rd_u64(unsigned long addr, unsigned long *out)
{
	if (addr & 7UL)
		return false;
	return cv_rd_safe(out, (const void *)addr, sizeof(*out));
}

static bool kname_eq(const char *p, const char *lit, int len)
{
	char tmp[32];
	int i;

	if (len <= 0 || len > (int)sizeof(tmp))
		return false;
	if (!cv_rd_safe(tmp, p, (size_t)len))
		return false;
	for (i = 0; i < len; i++) {
		if (tmp[i] != lit[i])
			return false;
	}
	return true;
}

/* 共享退出屏障与内核标准同步原语 */
static atomic_t cvchg_exiting = ATOMIC_INIT(0);
static DEFINE_SPINLOCK(puc_spin);
static DEFINE_SPINLOCK(warm_spin);
static DEFINE_MUTEX(full_kp_mutex);

static void puc_restore_all(void);
static void warm_restore_all(bool clear_cap);
static void full_hook_disable_sync(void);

/* ============================================================================
 * 钩子 B：满充投票屏蔽（full_hook —— 默认关闭且不注册 kprobe，按需动态挂/卸）
 * ==========================================================================*/
static int full_hook;
static bool vote_kp_ok;
static atomic_t full_seen    = ATOMIC_INIT(0);
static atomic_t full_blocked = ATOMIC_INIT(0);

static bool vote_target_votable(unsigned long votable)
{
	unsigned long name_ptr = 0;

	if (!cv_rd_u64(votable, &name_ptr))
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
	bool clear_val = false;
	bool matched = false;

	if (!READ_ONCE(full_hook))
		return 0;

	atomic_inc(&full_seen);

	if (!((u32)regs->regs[2] & 1u))
		return 0;

	if (kname_eq(client, "CHG_FULL_VOTER", 15)) {
		matched = true;
	} else if (kname_eq(client, "CHG_FULL_COOL_VOTER", 20) ||
		   kname_eq(client, "CHG_FULL_WARM_VOTER", 20)) {
		matched = true;
		clear_val = true;
	}

	if (matched && vote_target_votable(votable)) {
		regs->regs[2] = 0;
		if (clear_val)
			regs->regs[3] = 0;
		atomic_inc(&full_blocked);
	}
	return 0;
}

static struct kprobe vote_kp = {
	.symbol_name = "vote",
	.pre_handler = vote_pre,
};

static void full_hook_disable_sync(void)
{
	mutex_lock(&full_kp_mutex);
	WRITE_ONCE(full_hook, 0);
	if (vote_kp_ok) {
		unregister_kprobe(&vote_kp);
		vote_kp_ok = false;
		vote_kp.addr = NULL;
	}
	mutex_unlock(&full_kp_mutex);
}

static int full_hook_set(const char *val, const struct kernel_param *kp)
{
	int v = 0, ret = kstrtoint(val, 0, &v);

	if (ret)
		return ret;
	if (!v) {
		full_hook_disable_sync();
		return 0;
	}

	mutex_lock(&full_kp_mutex);
	if (atomic_read(&cvchg_exiting)) {
		mutex_unlock(&full_kp_mutex);
		return -ENODEV;
	}
	if (!vote_kp_ok) {
		vote_kp.addr = NULL;
		vote_kp.flags = 0;
		ret = register_kprobe(&vote_kp);
		if (ret) {
			mutex_unlock(&full_kp_mutex);
			pr_warn("cvchg: dynamic register_kprobe(vote) -> %d\n", ret);
			return ret;
		}
		vote_kp_ok = true;
		pr_info("cvchg: vote kprobe dynamically attached @ %px\n", vote_kp.addr);
	}
	WRITE_ONCE(full_hook, 1);
	mutex_unlock(&full_kp_mutex);
	return 0;
}

static const struct kernel_param_ops full_hook_ops = {
	.set = full_hook_set,
	.get = cv_int_get,
};
module_param_cb(full_hook, &full_hook_ops, &full_hook, 0644);
MODULE_PARM_DESC(full_hook, "1 = dynamically attach vote kprobe and suppress CHG_FULL* (default 0)");

static int full_stat_get(char *buf, const struct kernel_param *kp)
{
	int n = 0;

	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&full_seen));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&full_blocked));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, READ_ONCE(vote_kp_ok) ? 1 : 0);
	buf[n++] = '\n';
	return n;
}

static const struct kernel_param_ops full_stat_ops = { .get = full_stat_get };
module_param_cb(full_stat, &full_stat_ops, NULL, 0444);
MODULE_PARM_DESC(full_stat, "read: vote_seen blocked kprobe_attached");

/* ============================================================================
 * 通用 ARM64 指令边界与符号地址探测（全部基于 copy_from_kernel_nofault）
 * ==========================================================================*/
static inline bool a64_is_ldr_w(u32 w)   { return (w & 0xFFC00000u) == 0xB9400000u; }
static inline bool a64_is_str_w(u32 w)   { return (w & 0xFFC00000u) == 0xB9000000u; }
static inline bool a64_is_add_wi(u32 w)  { return (w & 0xFFC00000u) == 0x11000000u; }
static inline bool a64_is_sub_wi(u32 w)  { return (w & 0xFFC00000u) == 0x51000000u; }
static inline u32  a64_rd(u32 w)         { return w & 0x1Fu; }
static inline u32  a64_rn(u32 w)         { return (w >> 5) & 0x1Fu; }
static inline u32  a64_imm12(u32 w)      { return (w >> 10) & 0xFFFu; }

static inline bool a64_is_fn_entry(u32 w)
{
	/* paciasp / pacibsp / bti c */
	return w == 0xD503233Fu || w == 0xD503237Fu || w == 0xD503245Fu;
}

static int fn_scan_insns(unsigned long fn, int max_n)
{
	int i;
	u32 w;

	if (!cv_rd_u32(fn, &w))
		return 0;
	for (i = 1; i < max_n; i++) {
		if (!cv_rd_u32(fn + (unsigned long)i * 4, &w))
			return i;
		if (a64_is_fn_entry(w))
			return i;
	}
	return max_n;
}

static unsigned long sym_probe_addr(const char *name)
{
	struct kprobe probe = { .symbol_name = name };
	unsigned long a;

	if (register_kprobe(&probe))
		return 0;
	a = (unsigned long)probe.addr;
	unregister_kprobe(&probe);
	if (!kaddr_range_ok(a, 4) || (a & 3))
		return 0;
	return a;
}

/* 更新寄存器基址位图：跟踪 mov xRd, x0；遇 bl/blr 清 x0..x18；遇写 xRd/xRt2 清对应位 */
static void cv_update_base_mask(u32 insn, u32 *mask)
{
	/* bl / blr：清 caller-saved x0..x18 */
	if ((insn & 0xFC000000u) == 0x94000000u ||
	    (insn & 0xFFFFFC1Fu) == 0xD63F0000u) {
		*mask &= ~0x7FFFFu;
		return;
	}
	/* mov xRd, x0 (orr xRd, xzr, x0) */
	if ((insn & 0xFFFFFFE0u) == 0xAA0003E0u) {
		u32 rd = insn & 0x1Fu;

		if (rd < 31) {
			if (*mask & 1u)
				*mask |= (1u << rd);
			else
				*mask &= ~(1u << rd);
		}
		return;
	}
	/* ldp 64/32：清 Rt 与 Rt2 */
	if ((insn & 0x3A400000u) == 0x28400000u) {
		u32 rt1 = insn & 0x1Fu;
		u32 rt2 = (insn >> 10) & 0x1Fu;

		if (rt1 < 31)
			*mask &= ~(1u << rt1);
		if (rt2 < 31)
			*mask &= ~(1u << rt2);
		return;
	}
	/* 写入 Rd 的指令：ldr64/32、adrp、add/adds/sub/subs imm、movz/movn/movk、orr-reg */
	if ((insn & 0xFFC00000u) == 0xF9400000u ||
	    (insn & 0xFFC00000u) == 0xB9400000u ||
	    (insn & 0x9F000000u) == 0x90000000u ||
	    (insn & 0x1F800000u) == 0x11000000u ||
	    (insn & 0x1F800000u) == 0x12800000u ||
	    (insn & 0x7F200000u) == 0x2A000000u) {
		u32 rd = insn & 0x1Fu;

		if (rd < 31)
			*mask &= ~(1u << rd);
	}
}

/* ============================================================================
 * 钩子 A：PPS/UFCS 阶梯表运行期改写（ladder_hook）
 * ==========================================================================*/
static int puc_hook_set(const char *val, const struct kernel_param *kp);
static const struct kernel_param_ops puc_hook_ops = {
	.set = puc_hook_set,
	.get = cv_int_get,
};
static int ladder_hook;
module_param_cb(ladder_hook, &puc_hook_ops, &ladder_hook, 0644);
MODULE_PARM_DESC(ladder_hook, "1 = allow last-row target_vbat rewrite; 0 = disable and restore (default 0)");

static int ladder_vbat = 4545;

static int ladder_vbat_set(const char *val, const struct kernel_param *kp)
{
	int v = 0, ret = kstrtoint(val, 0, &v);
	unsigned long flags;

	if (ret)
		return ret;
	if (v < 4400 || v > 4590)
		return -EINVAL;
	spin_lock_irqsave(&puc_spin, flags);
	if (atomic_read(&cvchg_exiting)) {
		spin_unlock_irqrestore(&puc_spin, flags);
		return -ENODEV;
	}
	WRITE_ONCE(ladder_vbat, v);
	spin_unlock_irqrestore(&puc_spin, flags);
	return 0;
}

static const struct kernel_param_ops ladder_vbat_ops = {
	.set = ladder_vbat_set,
	.get = cv_int_get,
};
module_param_cb(ladder_vbat, &ladder_vbat_ops, &ladder_vbat, 0644);
MODULE_PARM_DESC(ladder_vbat, "target mV for last level (4400..4590, default 4545)");

#define PUC_DESC_OFF_DEFAULT  0x448
#define PUC_ROW_SZ            0x14
#define PUC_ROW_VBAT          0x04
#define PUC_MAXROWS           32
#define PUC_MAXSAVE           256

static unsigned long g_puc_addr;
static int g_desc_off = PUC_DESC_OFF_DEFAULT;
static int g_ladder_src;

static bool puc_entry_ok(u32 insn)
{
	/* 严格合法函数入口：paciasp / pacibsp / bti c / bti jc / mov x29,sp / stp x29,x30 / sub sp */
	switch (insn) {
	case 0xD503233F:
	case 0xD503237F:
	case 0xD503245F:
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

/* 兼容 Clang 指令调度：扫描前 16 条指令，允许 adrp 与 add 相距 1..4 条指令 */
static unsigned long cv_anchor_desc(unsigned long fn)
{
	u32 w[16];
	int n = fn_scan_insns(fn, 16);
	int i, j;

	for (i = 0; i < n; i++) {
		if (!cv_rd_u32(fn + (unsigned long)i * 4, &w[i])) {
			n = i;
			break;
		}
	}
	for (i = 0; i < n; i++) {
		u32 reg;
		int lim;

		if ((w[i] & 0x9F000000u) != 0x90000000u)
			continue;
		reg = w[i] & 0x1Fu;
		lim = (i + 5 < n) ? (i + 5) : n;
		for (j = i + 1; j < lim; j++) {
			if ((w[j] & 0xFFC00000u) == 0x91000000u &&
			    (w[j] & 0x1Fu) == reg &&
			    ((w[j] >> 5) & 0x1Fu) == reg)
				return cv_adrp_add(fn + (unsigned long)i * 4, w[i], w[j]);
		}
	}
	return 0;
}

static bool cv_fingerprint(unsigned long fn, int *desc_off)
{
	u32 w[64];
	u32 base_mask = 1u;
	int n = fn_scan_insns(fn, 64);
	int i, j;

	if (n < 12)
		return false;
	for (i = 0; i < n; i++) {
		if (!cv_rd_u32(fn + (unsigned long)i * 4, &w[i]))
			return false;
	}
	for (i = 0; i < n; i++) {
		if ((w[i] & 0xFFC00000u) == 0xF9400000u) {
			u32 rn1 = (w[i] >> 5) & 0x1Fu;
			int o1 = (int)(((w[i] >> 10) & 0xFFFu) * 8);

			if ((base_mask & (1u << rn1)) && o1 >= 0x200 && o1 <= 0x800) {
				u32 inner_mask = base_mask;

				cv_update_base_mask(w[i], &inner_mask);
				for (j = i + 1; j < n; j++) {
					if (a64_is_ldr_w(w[j])) {
						u32 rn2 = a64_rn(w[j]);
						int o2 = (int)(a64_imm12(w[j]) * 4);

						if ((inner_mask & (1u << rn2)) && o2 == o1 + 8) {
							*desc_off = o1;
							return true;
						}
					}
					cv_update_base_mask(w[j], &inner_mask);
				}
			}
		}
		cv_update_base_mask(w[i], &base_mask);
	}
	return false;
}

static bool cv_has_stride(unsigned long fn)
{
	int n = fn_scan_insns(fn, 80);
	int i;
	u32 w;

	for (i = 0; i < n; i++) {
		if (!cv_rd_u32(fn + (unsigned long)i * 4, &w))
			return false;
		/* 兼容 32 位 movz w?, #0x14 (0x52800000) 与 64 位 movz x?, #0x14 (0xD2800000) */
		if ((w & 0x7FE00000u) == 0x52800000u && ((w >> 5) & 0xFFFFu) == 0x14u)
			return true;
	}
	return false;
}

static int cv_resolve_puc(void)
{
	static const unsigned long slots[4] = { 0x38, 0x40, 0x30, 0x48 };
	unsigned long an, desc, matched_gd = 0;
	int matched_doff = 0, matches = 0, s;

	an = sym_probe_addr("puc2_strategy_register");
	if (!an) {
		pr_err("cvchg: anchor puc2_strategy_register unresolvable\n");
		return -ENOENT;
	}
	desc = cv_anchor_desc(an);
	if (!kaddr_range_ok(desc, 0x50) || (desc & 7)) {
		pr_err("cvchg: anchor desc decode failed %#lx\n", desc);
		return -EINVAL;
	}

	for (s = 0; s < 4; s++) {
		unsigned long gd = 0;
		u32 entry = 0;
		int doff = 0;

		if (!cv_rd_u64(desc + slots[s], &gd) || (gd & 3))
			continue;
		if (!cv_rd_u32(gd, &entry) || !puc_entry_ok(entry))
			continue;
		if (!cv_fingerprint(gd, &doff))
			continue;
		if (!cv_has_stride(gd))
			continue;
		matched_gd = gd;
		matched_doff = doff;
		matches++;
	}

	if (matches != 1) {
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

static atomic_t puc_calls       = ATOMIC_INIT(0);
static atomic_t puc_patch       = ATOMIC_INIT(0);
static atomic_t puc_poisoned    = ATOMIC_INIT(0);
static atomic_t puc_skipped     = ATOMIC_INIT(0);
static atomic_t puc_skip_reason = ATOMIC_INIT(0);
static bool puc_skip_logged;

struct puc_save {
	unsigned long addr;
	u32 orig;
	u32 patched;
};
static struct puc_save puc_saved[PUC_MAXSAVE];
static int puc_saved_n;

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
		u32 cur = 0;

		if (!puc_saved[i].addr)
			continue;
		if (!cv_rd_u32(puc_saved[i].addr, &cur) || cur != puc_saved[i].patched) {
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

	spin_lock_irqsave(&puc_spin, flags);
	puc_restore_all_locked(&done, &skip, &first_skip);
	spin_unlock_irqrestore(&puc_spin, flags);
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
		spin_lock_irqsave(&puc_spin, flags);
		if (atomic_read(&cvchg_exiting)) {
			spin_unlock_irqrestore(&puc_spin, flags);
			return -ENODEV;
		}
		WRITE_ONCE(ladder_hook, 1);
		spin_unlock_irqrestore(&puc_spin, flags);
	} else {
		spin_lock_irqsave(&puc_spin, flags);
		WRITE_ONCE(ladder_hook, 0);
		puc_restore_all_locked(&done, &skip, &first_skip);
		spin_unlock_irqrestore(&puc_spin, flags);
		puc_restore_log(done, skip, first_skip);
	}
	return 0;
}

static int puc_pre(struct kprobe *kp, struct pt_regs *regs)
{
	unsigned long puc = (unsigned long)regs->regs[0];
	unsigned long desc = 0, rows = 0;
	u32 num = 0, prev_vbat = 0, row[5];
	int want, i;

	if (!READ_ONCE(ladder_hook) || !kaddr_valid(puc) || (puc & 7))
		return 0;

	atomic_inc(&puc_calls);

	if (atomic_read(&puc_poisoned))
		return 0;

	if (!cv_rd_u64(puc + (unsigned long)g_desc_off, &desc) || (desc & 7))
		return puc_skip(1, "curve_desc ptr", 0, (u32)desc);
	if (!cv_rd_u64(desc, &rows) || !cv_rd_u32(desc + 0x8, &num))
		return puc_skip(2, "rows/num fault", num, (u32)rows);
	if ((rows & 3) || num < 1 || num > PUC_MAXROWS)
		return puc_skip(3, "rows/num out of range", num, PUC_MAXROWS);
	if (!kaddr_range_ok(rows, (size_t)num * PUC_ROW_SZ))
		return puc_skip(2, "rows range invalid", num, (u32)rows);

	for (i = 0; i < (int)num; i++) {
		if (!cv_rd_safe(row, (const void *)(rows + (unsigned long)i * PUC_ROW_SZ), PUC_ROW_SZ))
			return puc_skip(4, "row fault", num, (u32)i);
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
	if (row[1] >= 4000 && want >= 4400 && want > (int)row[1] && want <= 4590) {
		unsigned long a = rows + (unsigned long)(num - 1) * PUC_ROW_SZ + PUC_ROW_VBAT;
		unsigned long flags;
		u32 cur_vbat = row[1];
		bool did_patch = false;
		bool table_full = false;

		spin_lock_irqsave(&puc_spin, flags);
		if (READ_ONCE(ladder_hook) && !atomic_read(&puc_poisoned) &&
		    cv_rd_u32(a, &cur_vbat) &&
		    cur_vbat >= 4000 && want > (int)cur_vbat) {
			if (puc_save_orig_locked(a, cur_vbat, (u32)want)) {
				WRITE_ONCE(*(u32 *)a, (u32)want);
				did_patch = true;
			} else {
				table_full = true;
			}
		}
		spin_unlock_irqrestore(&puc_spin, flags);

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

static struct kprobe puc_kp = {
	.pre_handler = puc_pre,
};
static bool puc_kp_ok;

static int puc_stat_get(char *buf, const struct kernel_param *kp)
{
	int n = 0;

	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&puc_calls));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&puc_patch));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, puc_kp_ok ? 1 : 0);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&puc_poisoned));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, g_ladder_src);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, g_desc_off);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&puc_skipped));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&puc_skip_reason));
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
static const struct kernel_param_ops warm_hook_ops = {
	.set = warm_hook_set,
	.get = cv_int_get,
};
module_param_cb(warm_hook, &warm_hook_ops, &warm_hook, 0644);
MODULE_PARM_DESC(warm_hook, "1 = raise UFCS/PPS WARM threshold 44.0->50.0C; 0 = restore & clear cache (default 0)");

static int g_ufcs_mon_nh, g_ufcs_mon_def;
static int g_ufcs_gw_nh,  g_ufcs_gw_def;
static int g_pps_mon_nh,  g_pps_mon_def;
static int g_pps_ac_nh,   g_pps_ac_def;

static bool warm_ufcs_mon_ok, warm_ufcs_gw_ok;
static bool warm_pps_mon_ok,  warm_pps_ac_ok;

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

/* 追踪函数内向 nh_off 重复回写的 default 源偏移（唯一最高频、命中 >=2 且 delta ∈ [0x20, 0x60]） */
static bool warm_trace_def_off(unsigned long fn, int n_insns, int nh_off, int *def_out)
{
	int def_offs[WARM_MAX_CANDS], def_cnts[WARM_MAX_CANDS];
	int n_def = 0, best_def = -1, best_cnt = 0, best_ties = 0;
	u32 base_mask = 1u;
	int i, j, k;

	for (i = 0; i < n_insns; i++) {
		u32 w = 0, treg, br;
		int low_k;

		if (!cv_rd_u32(fn + (unsigned long)i * 4, &w))
			break;
		if (a64_is_str_w(w)) {
			br = a64_rn(w);
			if ((base_mask & (1u << br)) && (int)(a64_imm12(w) * 4) == nh_off) {
				treg = a64_rd(w);
				low_k = i > 13 ? i - 13 : 0;
				for (k = i - 1; k >= low_k; k--) {
					u32 wk = 0;

					if (!cv_rd_u32(fn + (unsigned long)k * 4, &wk))
						break;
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
								if (!found) {
									if (n_def >= WARM_MAX_CANDS)
										return false;
									def_offs[n_def] = doff;
									def_cnts[n_def] = 1;
									n_def++;
								}
							}
						}
						break;
					}
					if ((wk & 0xFC000000u) == 0x94000000u ||
					    (wk & 0xFFFFFC1Fu) == 0xD63F0000u)
						break;
					if (((wk & 0x1F800000u) == 0x11000000u ||
					     (wk & 0x1F800000u) == 0x12800000u ||
					     (wk & 0xFFE0FFE0u) == 0x2A0003E0u) &&
					    a64_rd(wk) == treg)
						break;
				}
			}
		}
		cv_update_base_mask(w, &base_mask);
	}

	for (j = 0; j < n_def; j++) {
		if (def_cnts[j] > best_cnt) {
			best_cnt = def_cnts[j];
			best_def = def_offs[j];
			best_ties = 1;
		} else if (def_cnts[j] == best_cnt) {
			best_ties++;
		}
	}
	if (best_cnt < 2 || best_ties != 1 || best_def < 0)
		return false;

	*def_out = best_def;
	return true;
}

/* 统一扫描 ldr ..(<=4).. add/sub #10 ..(<=4).. str 滞回偏移（need_both: C15/16 需同时命中 +10 与 -10） */
static bool warm_scan_hyst(unsigned long fn, int max_insns, bool need_both,
			   int *nh_out, int *def_out)
{
	int n_insns = fn_scan_insns(fn, max_insns);
	int add_offs[WARM_MAX_CANDS], sub_offs[WARM_MAX_CANDS];
	int n_add = 0, n_sub = 0;
	u32 base_mask = 1u;
	int nh_off = -1, matches = 0;
	int i, j, k;

	if (n_insns < 32)
		return false;

	for (i = 0; i < n_insns; i++) {
		u32 w0 = 0;

		if (!cv_rd_u32(fn + (unsigned long)i * 4, &w0))
			break;
		if (a64_is_ldr_w(w0)) {
			u32 br = a64_rn(w0);
			u32 rt = a64_rd(w0);
			int off = (int)(a64_imm12(w0) * 4);

			if ((base_mask & (1u << br)) && off >= 0x100) {
				int lim_j = (i + 5 < n_insns) ? (i + 5) : n_insns;

				for (j = i + 1; j < lim_j; j++) {
					u32 w1 = 0;
					bool is_add, is_sub;
					u32 r2;
					int lim_k;

					if (!cv_rd_u32(fn + (unsigned long)j * 4, &w1))
						break;
					is_add = need_both && a64_is_add_wi(w1) &&
						 a64_rn(w1) == rt && a64_imm12(w1) == 10u;
					is_sub = a64_is_sub_wi(w1) &&
						 a64_rn(w1) == rt && a64_imm12(w1) == 10u;
					if (!is_add && !is_sub)
						continue;
					r2 = a64_rd(w1);
					lim_k = (j + 5 < n_insns) ? (j + 5) : n_insns;
					for (k = j + 1; k < lim_k; k++) {
						u32 w2 = 0;

						if (!cv_rd_u32(fn + (unsigned long)k * 4, &w2))
							break;
						if (a64_is_str_w(w2) && a64_rn(w2) == br &&
						    a64_rd(w2) == r2 &&
						    (int)(a64_imm12(w2) * 4) == off) {
							if (is_add && !warm_add_uniq(add_offs, &n_add, WARM_MAX_CANDS, off))
								return false;
							if (is_sub && !warm_add_uniq(sub_offs, &n_sub, WARM_MAX_CANDS, off))
								return false;
							break;
						}
					}
				}
			}
		}
		cv_update_base_mask(w0, &base_mask);
	}

	if (need_both) {
		for (i = 0; i < n_add; i++) {
			for (j = 0; j < n_sub; j++) {
				if (sub_offs[j] == add_offs[i]) {
					nh_off = add_offs[i];
					matches++;
					break;
				}
			}
		}
		if (matches != 1)
			return false;
	} else {
		if (n_sub != 1)
			return false;
		nh_off = sub_offs[0];
	}

	if (!warm_trace_def_off(fn, n_insns, nh_off, def_out))
		return false;

	*nh_out = nh_off;
	return true;
}

/* 辅助函数 sub #10 扫描：want_off > 0 精确匹配；want_off == 0 要求全函数唯一命中（fail-closed） */
static bool warm_scan_sub10(unsigned long fn, int want_off, int *nh_out)
{
	int n_insns = fn_scan_insns(fn, WARM_SUB10_MAX_INSNS);
	u32 base_mask = 1u;
	int cands[WARM_MAX_CANDS];
	int n_cands = 0;
	int i, j;

	if (n_insns < 16)
		return false;

	for (i = 0; i < n_insns; i++) {
		u32 w0 = 0;

		if (!cv_rd_u32(fn + (unsigned long)i * 4, &w0))
			break;
		if (a64_is_ldr_w(w0)) {
			u32 br = a64_rn(w0);
			u32 rt = a64_rd(w0);
			int off = (int)(a64_imm12(w0) * 4);

			if ((base_mask & (1u << br)) && off >= 0x100) {
				int lim_j = (i + 4 < n_insns) ? (i + 4) : n_insns;

				for (j = i + 1; j < lim_j; j++) {
					u32 w1 = 0;

					if (!cv_rd_u32(fn + (unsigned long)j * 4, &w1))
						break;
					if (a64_is_sub_wi(w1) && a64_imm12(w1) == 10u && a64_rn(w1) == rt) {
						if (want_off > 0) {
							if (off == want_off) {
								*nh_out = want_off;
								return true;
							}
						} else if (!warm_add_uniq(cands, &n_cands, WARM_MAX_CANDS, off)) {
							return false;
						}
						break;
					}
				}
			}
		}
		cv_update_base_mask(w0, &base_mask);
	}
	if (want_off > 0 || n_cands != 1)
		return false;
	*nh_out = cands[0];
	return true;
}

static int warm_apply_slot_locked(struct warm_slot *s, unsigned long def_a,
				  unsigned long nh_a, s32 *out_lo, s32 *out_hi, s32 *out_def)
{
	u32 raw_lo = 0, raw_nh = 0, raw_hi = 0, raw_def = 0;
	s32 v_lo, v_nh, v_hi, v_def;
	bool lo_ok;

	if (!s->captured) {
		if (!cv_rd_u32(nh_a - 4, &raw_lo) ||
		    !cv_rd_u32(nh_a, &raw_nh) ||
		    !cv_rd_u32(nh_a + 4, &raw_hi) ||
		    !cv_rd_u32(def_a, &raw_def))
			return -1;
		v_lo  = (s32)raw_lo;
		v_nh  = (s32)raw_nh;
		v_hi  = (s32)raw_hi;
		v_def = (s32)raw_def;

		lo_ok = (v_lo == -22) || (v_lo >= 250 && v_lo <= 440 && v_lo < v_def);
		if (!lo_ok ||
		    v_nh < 400 || v_nh > 480 ||
		    v_hi <= WARM_TARGET_TEMP || v_hi > 560 ||
		    v_def < 410 || v_def > 470)
			return -1;

		s->def_addr  = def_a;
		s->nh_addr   = nh_a;
		s->orig_def  = v_def;
		s->over_high = v_hi;
		WRITE_ONCE(s->captured, true);
		*out_lo = v_lo;
		*out_hi = v_hi;
		*out_def = v_def;
	} else {
		u32 cur_def = 0, cur_hi = 0;

		if (s->def_addr != def_a || s->nh_addr != nh_a)
			return -2;
		if (!cv_rd_u32(s->nh_addr - 4, &raw_lo) ||
		    !cv_rd_u32(s->def_addr, &cur_def) ||
		    !cv_rd_u32(s->nh_addr + 4, &cur_hi))
			return -3;
		if ((s32)cur_hi != s->over_high ||
		    ((s32)cur_def != s->orig_def && (s32)cur_def != WARM_TARGET_TEMP))
			return -4;
		*out_lo = (s32)raw_lo;
		*out_hi = s->over_high;
		*out_def = s->orig_def;
	}

	if (!s->active) {
		WRITE_ONCE(*(s32 *)s->def_addr, WARM_TARGET_TEMP);
		WRITE_ONCE(*(s32 *)s->nh_addr, WARM_TARGET_TEMP);
		WRITE_ONCE(s->active, true);
		return 1;
	}
	return 0;
}

static void warm_restore_all_locked(int *restored, int *skipped, bool clear_cap)
{
	int i, done = 0, skip = 0;

	for (i = 0; i < WARM_SLOT_NUM; i++) {
		struct warm_slot *s = &warm_slots[i];
		u32 raw_def = 0, raw_nh = 0;
		bool restored_any = false;

		if (!s->captured)
			continue;
		if (s->active) {
			if (cv_rd_u32(s->def_addr, &raw_def) && (s32)raw_def == WARM_TARGET_TEMP) {
				WRITE_ONCE(*(s32 *)s->def_addr, s->orig_def);
				restored_any = true;
			}
			if (cv_rd_u32(s->nh_addr, &raw_nh) &&
			    (s32)raw_nh > s->orig_def && (s32)raw_nh <= WARM_TARGET_TEMP + 20) {
				WRITE_ONCE(*(s32 *)s->nh_addr, s->orig_def);
				restored_any = true;
			}
			if (restored_any)
				done++;
			else
				skip++;
			WRITE_ONCE(s->active, false);
		}
		if (clear_cap) {
			WRITE_ONCE(s->captured, false);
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

	spin_lock_irqsave(&warm_spin, flags);
	warm_restore_all_locked(&done, &skip, clear_cap);
	spin_unlock_irqrestore(&warm_spin, flags);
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
	if (!kaddr_range_ok(def_a, 4) || (def_a & 3) ||
	    !kaddr_range_ok(nh_a - 4, 12) || (nh_a & 3)) {
		atomic_inc(&warm_skipped);
		return;
	}

	spin_lock_irqsave(&warm_spin, flags);
	if (READ_ONCE(warm_hook) && !atomic_read(&cvchg_exiting))
		rc = warm_apply_slot_locked(s, def_a, nh_a, &v_lo, &v_hi, &v_def);
	spin_unlock_irqrestore(&warm_spin, flags);

	if (rc > 0) {
		atomic_inc(&warm_patched);
		pr_info("cvchg: warm %s patched %d -> %d (lo=%d hi=%d def=%px nh=%px)\n",
			s->tag, v_def, WARM_TARGET_TEMP, v_lo, v_hi,
			(void *)def_a, (void *)nh_a);
	} else if (rc < 0) {
		atomic_inc(&warm_skipped);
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

static struct kprobe warm_ufcs_mon_kp = { .pre_handler = warm_ufcs_mon_pre };
static struct kprobe warm_ufcs_gw_kp  = {
	.symbol_name = "oplus_ufcs_gauge_update_work",
	.pre_handler = warm_ufcs_gw_pre,
};
static struct kprobe warm_pps_mon_kp  = { .pre_handler = warm_pps_mon_pre };
static struct kprobe warm_pps_ac_kp   = {
	.symbol_name = "oplus_pps_charge_allow_check",
	.pre_handler = warm_pps_ac_pre,
};

static int warm_hook_set(const char *val, const struct kernel_param *kp)
{
	int v = 0, ret = kstrtoint(val, 0, &v);
	int done = 0, skip = 0;
	unsigned long flags;

	if (ret)
		return ret;
	if (v) {
		spin_lock_irqsave(&warm_spin, flags);
		if (atomic_read(&cvchg_exiting)) {
			spin_unlock_irqrestore(&warm_spin, flags);
			return -ENODEV;
		}
		WRITE_ONCE(warm_hook, 1);
		spin_unlock_irqrestore(&warm_spin, flags);
	} else {
		/* 停用即还原并清空缓存地址，下次开启重新走四重指纹捕获，杜绝陈旧堆指针 UAF */
		spin_lock_irqsave(&warm_spin, flags);
		WRITE_ONCE(warm_hook, 0);
		warm_restore_all_locked(&done, &skip, true);
		spin_unlock_irqrestore(&warm_spin, flags);
		warm_restore_log(done, skip);
	}
	return 0;
}

static int warm_stat_get(char *buf, const struct kernel_param *kp)
{
	int u_cap, u_act, u_orig, p_cap, p_act, p_orig;
	unsigned long flags;
	int n = 0;

	spin_lock_irqsave(&warm_spin, flags);
	u_cap  = warm_slots[WARM_SLOT_UFCS].captured ? 1 : 0;
	u_act  = warm_slots[WARM_SLOT_UFCS].active ? 1 : 0;
	u_orig = warm_slots[WARM_SLOT_UFCS].orig_def;
	p_cap  = warm_slots[WARM_SLOT_PPS].captured ? 1 : 0;
	p_act  = warm_slots[WARM_SLOT_PPS].active ? 1 : 0;
	p_orig = warm_slots[WARM_SLOT_PPS].orig_def;
	spin_unlock_irqrestore(&warm_spin, flags);

	n += int_str_n(buf + n, PAGE_SIZE - n, (warm_ufcs_mon_ok || warm_ufcs_gw_ok) ? 1 : 0);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, u_cap);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, u_act);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, u_orig);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, (warm_pps_mon_ok || warm_pps_ac_ok) ? 1 : 0);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, p_cap);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, p_act);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, p_orig);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&warm_calls));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&warm_patched));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&warm_skipped));
	buf[n++] = '\n';
	return n;
}

static const struct kernel_param_ops warm_stat_ops = { .get = warm_stat_get };
module_param_cb(warm_stat, &warm_stat_ops, NULL, 0444);
MODULE_PARM_DESC(warm_stat, "read: u_ok u_cap u_act u_orig p_ok p_cap p_act p_orig calls patched skipped");

static void __init warm_init_hooks(void)
{
	unsigned long fn_mon, fn_aux;
	int delta;
	bool ufcs_split = false, pps_split = false;

	fn_mon = sym_probe_addr("oplus_ufcs_set_current_temp_normal_range");
	if (fn_mon && warm_scan_hyst(fn_mon, 512, false, &g_ufcs_mon_nh, &g_ufcs_mon_def)) {
		warm_ufcs_mon_kp.symbol_name = "oplus_ufcs_set_current_temp_normal_range";
		ufcs_split = true;
	} else {
		fn_mon = sym_probe_addr("oplus_ufcs_monitor_work");
		if (fn_mon && warm_scan_hyst(fn_mon, WARM_SCAN_MAX_INSNS, true, &g_ufcs_mon_nh, &g_ufcs_mon_def))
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
			fn_aux = sym_probe_addr("oplus_ufcs_gauge_update_work");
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

	fn_mon = sym_probe_addr("oplus_pps_set_current_temp_normal_range");
	if (fn_mon && warm_scan_hyst(fn_mon, 512, false, &g_pps_mon_nh, &g_pps_mon_def)) {
		warm_pps_mon_kp.symbol_name = "oplus_pps_set_current_temp_normal_range";
		pps_split = true;
	} else {
		fn_mon = sym_probe_addr("oplus_pps_monitor_work");
		if (fn_mon && warm_scan_hyst(fn_mon, WARM_SCAN_MAX_INSNS, true, &g_pps_mon_nh, &g_pps_mon_def))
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
			fn_aux = sym_probe_addr("oplus_pps_charge_allow_check");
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
 * 钩子 D：UFCS ADSP ufcs_power_ready 超时死锁自愈（pdo_hook，寄存器活跃性校验 + fail-closed）
 * ==========================================================================*/
#define PDO_SCAN_MAX_INSNS    512
#define A64_MOV_W0_WZR        0x2A1F03E0u
#define A64_MOVZ_W0_0         0x52800000u
#define A64_MOV_W0_NEG1       0x12800000u
#define A64_MOV_W0_20         0x52800280u

static int pdo_hook;
static int pdo_hook_set(const char *val, const struct kernel_param *kp)
{
	int v = 0, ret = kstrtoint(val, 0, &v);

	if (ret)
		return ret;
	if (v && atomic_read(&cvchg_exiting))
		return -ENODEV;
	WRITE_ONCE(pdo_hook, v ? 1 : 0);
	return 0;
}

static const struct kernel_param_ops pdo_hook_ops = {
	.set = pdo_hook_set,
	.get = cv_int_get,
};
module_param_cb(pdo_hook, &pdo_hook_ops, &pdo_hook, 0644);
MODULE_PARM_DESC(pdo_hook, "1 = recover bcdev->ufcs_power_ready after 740ms timeout (default 0)");

static bool pdo_kp_ok;
static int g_pdo_err_off;
static int g_pdo_ready_rn;
static int g_pdo_ready_imm;
static int g_pdo_online_rn;
static int g_pdo_online_off;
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

/* 检测指令是否覆写 callee-saved 寄存器 r（19..28） */
static bool a64_writes_reg(u32 insn, u32 r)
{
	/* ldp 64/32 */
	if ((insn & 0x3A400000u) == 0x28400000u)
		return (insn & 0x1Fu) == r || ((insn >> 10) & 0x1Fu) == r;
	/* ldr 64/32/byte/half、adrp、add/sub imm、movz/movn/movk、逻辑/移位寄存器写 Rd */
	if ((insn & 0xBFC00000u) == 0xB9400000u ||
	    (insn & 0xFFC00000u) == 0x39400000u ||
	    (insn & 0x9F000000u) == 0x90000000u ||
	    (insn & 0x1F800000u) == 0x11000000u ||
	    (insn & 0x1F800000u) == 0x12800000u ||
	    (insn & 0x1F000000u) == 0x0A000000u ||
	    (insn & 0x1F000000u) == 0x0B000000u)
		return (insn & 0x1Fu) == r;
	return false;
}

static bool pdo_scan_adsp_ufcs_pdo_set(unsigned long fn)
{
	int n_insns = fn_scan_insns(fn, PDO_SCAN_MAX_INSNS);
	int strb_cnt = 0, err_cnt = 0, loop_cnt = 0;
	int ready_rn = -1, ready_imm = -1;
	int online_rn = -1, online_off = -1;
	int err_idx = -1, loop_idx = -1;
	bool has_exit = false;
	int exit_imm = -1;
	int i;

	if (n_insns < 64)
		return false;

	for (i = 0; i < n_insns; i++) {
		u32 w = 0, prev = 0;

		if (!cv_rd_u32(fn + (unsigned long)i * 4, &w))
			return false;
		if (i >= 1 && cv_rd_u32(fn + (unsigned long)(i - 1) * 4, &prev) &&
		    (prev == A64_MOV_W0_WZR || prev == A64_MOVZ_W0_0) &&
		    a64_is_strb_wzr_uimm(w)) {
			ready_rn = (int)a64_rn(w);
			ready_imm = (int)a64_imm12(w);
			strb_cnt++;
		}
		if (w == A64_MOV_W0_NEG1) {
			err_idx = i;
			err_cnt++;
		}
	}

	if (strb_cnt != 1 || err_cnt != 1 || ready_rn < 19 || ready_rn > 28 || err_idx <= 0)
		return false;

	for (i = 4; i < n_insns; i++) {
		u32 w = 0, w_cbz = 0, w_ldr = 0, w_m3 = 0, w_m4 = 0;
		int ready_idx = -1;

		if (!cv_rd_u32(fn + (unsigned long)i * 4, &w) || w != A64_MOV_W0_20)
			continue;
		if (!cv_rd_u32(fn + (unsigned long)(i - 1) * 4, &w_cbz) ||
		    !cv_rd_u32(fn + (unsigned long)(i - 2) * 4, &w_ldr) ||
		    !a64_is_cbz_w(w_cbz) || !a64_is_ldr_w(w_ldr) ||
		    a64_rd(w_cbz) != a64_rd(w_ldr))
			continue;
		if (!cv_rd_u32(fn + (unsigned long)(i - 3) * 4, &w_m3) ||
		    !cv_rd_u32(fn + (unsigned long)(i - 4) * 4, &w_m4))
			continue;

		if (a64_is_cbnz_w(w_m3) && a64_is_ldrb_uimm(w_m4) &&
		    a64_rd(w_m3) == a64_rd(w_m4) &&
		    (int)a64_rn(w_m4) == ready_rn && (int)a64_imm12(w_m4) == ready_imm) {
			ready_idx = i - 4;
		} else if (i >= 5) {
			u32 w_m5 = 0;

			if (cv_rd_u32(fn + (unsigned long)(i - 5) * 4, &w_m5) &&
			    a64_is_beq(w_m3) && a64_is_cmp_wi1(w_m4) && a64_is_ldrb_uimm(w_m5) &&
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
			u32 w_eb = 0, w_el = 0;

			if (cv_rd_u32(fn + (unsigned long)(ready_idx - 1) * 4, &w_eb) &&
			    cv_rd_u32(fn + (unsigned long)(ready_idx - 2) * 4, &w_el) &&
			    (a64_is_cbnz_w(w_eb) || a64_is_tbnz_w0(w_eb)) &&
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

	/* 强制 fail-closed：必须唯一循环、必须捕获 exit_flag、且 err_idx 位于循环之后 */
	if (loop_cnt != 1 || !has_exit || err_idx <= loop_idx)
		return false;

	/* 寄存器活跃性校验：loop_idx..err_idx 之间不得覆写或 epilogue 恢复 ready_rn / online_rn */
	for (i = loop_idx; i < err_idx; i++) {
		u32 w = 0;

		if (!cv_rd_u32(fn + (unsigned long)i * 4, &w))
			return false;
		if (a64_writes_reg(w, (u32)ready_rn) || a64_writes_reg(w, (u32)online_rn))
			return false;
	}

	g_pdo_err_off    = err_idx * 4;
	g_pdo_ready_rn   = ready_rn;
	g_pdo_ready_imm  = ready_imm;
	g_pdo_online_rn  = online_rn;
	g_pdo_online_off = online_off;
	g_pdo_exit_imm   = exit_imm;
	return true;
}

static int pdo_err_pre(struct kprobe *kp, struct pt_regs *regs)
{
	unsigned long ready_base, online_base, ready_addr, online_addr, exit_addr;
	u32 online_val = 0;
	u8 ready_val = 1, exit_val = 1;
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
	exit_addr   = ready_base + (unsigned long)g_pdo_exit_imm;

	if (!cv_rd_u32(online_addr, &online_val) || online_val == 0) {
		atomic_inc(&pdo_skipped);
		return 0;
	}
	if (!cv_rd_u8(ready_addr, &ready_val) || ready_val != 0) {
		atomic_inc(&pdo_skipped);
		return 0;
	}
	if (!cv_rd_u8(exit_addr, &exit_val) || exit_val != 0) {
		atomic_inc(&pdo_skipped);
		return 0;
	}

	WRITE_ONCE(*(u8 *)ready_addr, 1);
	rec = atomic_inc_return(&pdo_recovered);
	if (rec <= 10 || (rec % 10) == 0)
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

	n += int_str_n(buf + n, PAGE_SIZE - n, pdo_kp_ok ? 1 : 0);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, g_pdo_err_off);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, g_pdo_ready_rn);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, g_pdo_ready_imm);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, g_pdo_online_off);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, g_pdo_exit_imm > 0 ? 1 : 0);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&pdo_hits));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&pdo_recovered));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&pdo_skipped));
	buf[n++] = '\n';
	return n;
}

static const struct kernel_param_ops pdo_stat_ops = { .get = pdo_stat_get };
module_param_cb(pdo_stat, &pdo_stat_ops, NULL, 0444);
MODULE_PARM_DESC(pdo_stat, "read: ok err_off ready_rn ready_imm online_off has_exit hits recovered skipped");

static void __init pdo_init_hook(void)
{
	unsigned long fn = sym_probe_addr("oplus_chg_adsp_ufcs_pdo_set");
	unsigned long err_addr;
	u32 insn = 0;
	int ret;

	if (!fn || !pdo_scan_adsp_ufcs_pdo_set(fn)) {
		pr_warn("cvchg: pdo fingerprint not matched, skipping ufcs_power_ready recovery hook\n");
		return;
	}
	err_addr = fn + (unsigned long)g_pdo_err_off;
	/* 注册前先安全验码，杜绝错误地址窗口 */
	if (!cv_rd_u32(err_addr, &insn) || insn != A64_MOV_W0_NEG1) {
		pr_warn("cvchg: pdo err opcode pre-check mismatch (%#x), skipping\n", insn);
		return;
	}
	pdo_err_kp.symbol_name = NULL;
	pdo_err_kp.offset = 0;
	pdo_err_kp.addr = (kprobe_opcode_t *)err_addr;
	ret = register_kprobe(&pdo_err_kp);
	if (ret == 0) {
		pdo_kp_ok = true;
		pr_info("cvchg: pdo kprobe @ %px (+%#x, ready=x%d+%#x online=x%d+%#x exit=%#x)\n",
			pdo_err_kp.addr, g_pdo_err_off,
			g_pdo_ready_rn, g_pdo_ready_imm,
			g_pdo_online_rn, g_pdo_online_off,
			g_pdo_exit_imm);
	} else {
		pr_warn("cvchg: register_kprobe(pdo) -> %d\n", ret);
	}
}

/* ============================================================================
 * 死人开关（Dead-Man's Switch）：/dev/cvchg_ctl
 * 守护进程 open("/dev/cvchg_ctl") 后持有 fd；一旦崩溃/SIGKILL/退出，内核自动调用
 * .release() 立即归零全部 4 处钩子并原子还原厂商内存（44.0℃ 与阶梯表）。
 * ==========================================================================*/
static atomic_t ctl_open_cnt = ATOMIC_INIT(0);
static atomic_t ctl_trips    = ATOMIC_INIT(0);
static bool ctl_misc_ok;

static void cvchg_restore_all_hooks_now(const char *why)
{
	unsigned long flags;
	bool had_any = READ_ONCE(full_hook) || READ_ONCE(ladder_hook) ||
		       READ_ONCE(warm_hook) || READ_ONCE(pdo_hook);

	WRITE_ONCE(pdo_hook, 0);
	full_hook_disable_sync();

	spin_lock_irqsave(&warm_spin, flags);
	WRITE_ONCE(warm_hook, 0);
	spin_unlock_irqrestore(&warm_spin, flags);
	warm_restore_all(true);

	spin_lock_irqsave(&puc_spin, flags);
	WRITE_ONCE(ladder_hook, 0);
	spin_unlock_irqrestore(&puc_spin, flags);
	puc_restore_all();

	if (had_any) {
		atomic_inc(&ctl_trips);
		pr_info("cvchg: dead-man's switch (%s) restored all hooks\n", why);
	}
}

static int cvchg_ctl_open(struct inode *inode, struct file *file)
{
	if (atomic_read(&cvchg_exiting))
		return -ENODEV;
	atomic_inc(&ctl_open_cnt);
	return 0;
}

static int cvchg_ctl_release(struct inode *inode, struct file *file)
{
	if (atomic_dec_and_test(&ctl_open_cnt))
		cvchg_restore_all_hooks_now("ctl fd closed");
	return 0;
}

static const struct file_operations cvchg_ctl_fops = {
	.owner   = THIS_MODULE,
	.open    = cvchg_ctl_open,
	.release = cvchg_ctl_release,
};

static struct miscdevice cvchg_ctl_misc = {
	.minor = MISC_DYNAMIC_MINOR,
	.name  = "cvchg_ctl",
	.fops  = &cvchg_ctl_fops,
	.mode  = 0600,
};

static int ctl_stat_get(char *buf, const struct kernel_param *kp)
{
	int n = 0;

	n += int_str_n(buf + n, PAGE_SIZE - n, ctl_misc_ok ? 1 : 0);
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&ctl_open_cnt));
	buf[n++] = ' ';
	n += int_str_n(buf + n, PAGE_SIZE - n, atomic_read(&ctl_trips));
	buf[n++] = '\n';
	return n;
}

static const struct kernel_param_ops ctl_stat_ops = { .get = ctl_stat_get };
module_param_cb(ctl_stat, &ctl_stat_ops, NULL, 0444);
MODULE_PARM_DESC(ctl_stat, "read: misc_ok open_cnt deadman_trips");

static int __init cvchg_init(void)
{
	int ret;

	/* 强制默认全关，防止 insmod 带参在扫描完成前提前激活钩子 */
	WRITE_ONCE(full_hook, 0);
	WRITE_ONCE(ladder_hook, 0);
	WRITE_ONCE(warm_hook, 0);
	WRITE_ONCE(pdo_hook, 0);

	/* 钩子 A：阶梯末档改写（先验序言再注册） */
	if (cv_resolve_puc() == 0) {
		puc_kp.symbol_name = NULL;
		puc_kp.offset = 0;
		puc_kp.addr = (kprobe_opcode_t *)g_puc_addr;
		ret = register_kprobe(&puc_kp);
		if (!ret) {
			puc_kp_ok = true;
			pr_info("cvchg: puc kprobe @ %px (src=%d desc_off=%#x vbat=%d)\n",
				puc_kp.addr, g_ladder_src, g_desc_off, ladder_vbat);
		} else {
			pr_warn("cvchg: register_kprobe(puc) -> %d\n", ret);
		}
	} else {
		pr_err("cvchg: puc anchor failed, ladder hook disabled (fail-closed)\n");
	}

	/* 钩子 B（full_hook）按需动态挂接，启动时不驻留热路径 vote() */

	/* 钩子 C：WARM 温区 44.0->50.0℃ 运行期可逆改写 */
	warm_init_hooks();

	/* 钩子 D：UFCS ADSP ufcs_power_ready 超时死锁自愈 */
	pdo_init_hook();

	if (!puc_kp_ok && !warm_ufcs_mon_ok && !warm_ufcs_gw_ok &&
	    !warm_pps_mon_ok && !warm_pps_ac_ok && !pdo_kp_ok) {
		pr_err("cvchg: no hooks registered, refusing to load (fail-safe)\n");
		return -ENOENT;
	}

	ret = misc_register(&cvchg_ctl_misc);
	if (ret == 0)
		ctl_misc_ok = true;
	else
		pr_warn("cvchg: misc_register(/dev/cvchg_ctl) -> %d (dead-man switch unavailable)\n", ret);

	pr_info("cvchg: ready (puc=%d vote=ondemand warm_ufcs=%d/%d warm_pps=%d/%d pdo=%d ctl=%d)\n",
		puc_kp_ok ? 1 : 0,
		warm_ufcs_mon_ok ? 1 : 0, warm_ufcs_gw_ok ? 1 : 0,
		warm_pps_mon_ok ? 1 : 0, warm_pps_ac_ok ? 1 : 0,
		pdo_kp_ok ? 1 : 0, ctl_misc_ok ? 1 : 0);
	return 0;
}

static void __exit cvchg_exit(void)
{
	unsigned long flags;

	/* 先置全局退出屏障，阻断一切新的 sysfs 开启与 /dev/cvchg_ctl 打开 */
	atomic_set(&cvchg_exiting, 1);

	if (ctl_misc_ok) {
		misc_deregister(&cvchg_ctl_misc);
		ctl_misc_ok = false;
	}

	spin_lock_irqsave(&puc_spin, flags);
	WRITE_ONCE(ladder_hook, 0);
	spin_unlock_irqrestore(&puc_spin, flags);

	spin_lock_irqsave(&warm_spin, flags);
	WRITE_ONCE(warm_hook, 0);
	spin_unlock_irqrestore(&warm_spin, flags);

	WRITE_ONCE(pdo_hook, 0);
	full_hook_disable_sync();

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

	pr_info("cvchg: unloaded (full=%d/%d puc=%d/%d warm=%d/%d pdo=%d/%d deadman=%d)\n",
		atomic_read(&full_seen), atomic_read(&full_blocked),
		atomic_read(&puc_calls), atomic_read(&puc_patch),
		atomic_read(&warm_calls), atomic_read(&warm_patched),
		atomic_read(&pdo_hits), atomic_read(&pdo_recovered),
		atomic_read(&ctl_trips));
}

module_init(cvchg_init);
module_exit(cvchg_exit);
MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("OnePlus 15/13 CV charge helper v3.2: nofault reads + /dev/cvchg_ctl dead-man switch + on-demand vote hook");
