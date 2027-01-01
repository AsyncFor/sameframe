// SPDX-License-Identifier: GPL-2.0
/*
 * sameframefd: receive D3D shared resources from the Windows host.
 *
 * Ported from dxgdrm_host.c of https://github.com/weaselway/dxgdrm at commit
 * bb943e8ddb8c621ad5815fde06be8764ccca9ef2 (GPL-2.0), with the DRM driver
 * replaced by the misc device /dev/sameframefd.
 *
 * A Windows process can give a D3D shared resource to the VM with
 * D3DKMTDuplicateHandle, at Medium integrity, with no elevation. The Windows
 * dxgkrnl sends DXGK_VMBCOMMAND_DUPLICATEHANDLE_HOST (5) on the global VMBus
 * channel and waits up to 5 s for a COMPLETETRANSACTION reply. Its 64-bit
 * payload is what the Windows caller gets back as the handle. The Linux
 * dxgkrnl does not know command 5: it logs "unexpected host message" and never
 * replies.
 *
 * So this module sees each packet of the channel right before dxgkrnl does,
 * through return probes on the VMBus packet iterator. It copies each command 5
 * to a work item and turns dxgkrnl's copy of the packet into a
 * SENDWNFNOTIFICATION, which dxgkrnl ignores. The work item builds a
 * dxgsharedresource the way dxgkrnl's own open-by-NT-handle path would, wraps
 * it in a "dxgresource" file with dxgkrnl's file operations, and replies with a
 * random token for it. The token reaches a Linux process by other means, which
 * trades it for an fd with SAMEFRAMEFD_IOC_CLAIM. To everything on Linux that fd is
 * a shared handle like the ones dxgkrnl makes.
 *
 * dxgkrnl is built into the kernel and exports none of this, so its symbols
 * come from kallsyms. If anything is missing the module does not load.
 */

#include <linux/anon_inodes.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/kallsyms.h>
#include <linux/kprobes.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/random.h>
#include <linux/sizes.h>
#include <linux/slab.h>
#include <linux/static_call.h>
#include <linux/uaccess.h>
#include <linux/vmalloc.h>
#include <linux/workqueue.h>

/* dxgkrnl's internal headers, from the kernel tree (see the Makefile). */
#include "dxgkrnl.h"
#include "dxgvmbus.h"

#include "sameframefd_uapi.h"

#define SAMEFRAMEFD_DUPLICATEHANDLE_HOST	5
#define SAMEFRAMEFD_SLOTS			32
#define SAMEFRAMEFD_TTL			(10 * HZ)
#define SAMEFRAMEFD_MAX_PACKET		SZ_64K

/*
 * Command 5, host to VM. Followed by the resource's private data, its runtime
 * data, and per allocation a sameframefd_host_alloc and its private data. The
 * layout was found by disassembling the Windows dxgkrnl.sys.
 */
struct sameframefd_host_dup {
	struct dxgkvmb_command_host_to_vm hdr;
	struct winluid host_adapter_luid;
	u64 transaction_id;
	u64 target_process;
	u32 desired_access;
	u32 host_shared_handle;
	u32 host_keyed_mutex_handle;
	u32 host_sync_object_handle;
	u32 resource_priv_data_size;
	u32 runtime_data_size;
	u32 num_allocations;
	u32 pad0;
	u32 shared_res_flags;
	u32 runtime_data_size2;
	u32 resource_priv_data_size2;
} __packed;

struct sameframefd_host_alloc {
	u32 alloc_flags;
	u32 priv_data_size;
	u8 describe_alloc[0x30];
} __packed;

/* COMPLETETRANSACTION, VM to host. */
struct sameframefd_host_complete_msg {
	struct dxgkvmb_command_vm_to_host hdr;
	s32 status;
	u32 pad;
	u64 transaction_id;
	u32 data_size;
	u32 pad2;
	u64 token;
} __packed;

/* dxgvmb_ext_header, which dxgkrnl keeps in dxgvmbus.c. */
struct sameframefd_ext_header {
	u32 command_offset;
	u32 reserved;
	struct winluid vgpu_luid;
};

struct sameframefd_work {
	struct work_struct work;
	u32 len;
	u8 data[];
};

struct sameframefd_slot {
	u64 token;
	struct file *file;
	unsigned long expires;
};

/*
 * The functions found through kallsyms are called through static calls, not
 * function pointers. With kernel IBT an indirect call must land on an ENDBR
 * instruction. objtool removes it from functions whose address the kernel never
 * takes, and the kprobe gives kallsyms_lookup_name's address past it. A static
 * call patches in a direct jump, which IBT does not check.
 */
DEFINE_STATIC_CALL_NULL(sameframefd_lookup, kallsyms_lookup_name);
DEFINE_STATIC_CALL_NULL(sameframefd_sr_create, dxgsharedresource_create);
DEFINE_STATIC_CALL_NULL(sameframefd_sr_destroy, dxgsharedresource_destroy);
DEFINE_STATIC_CALL_NULL(sameframefd_send_sync_msg, dxgvmb_send_sync_msg);
DEFINE_STATIC_CALL_NULL(sameframefd_channel_lock, dxgglobal_acquire_channel_lock);
DEFINE_STATIC_CALL_NULL(sameframefd_channel_unlock, dxgglobal_release_channel_lock);
DEFINE_STATIC_CALL_NULL(sameframefd_adapters_lock, dxgglobal_acquire_adapter_list_lock);
DEFINE_STATIC_CALL_NULL(sameframefd_adapters_unlock, dxgglobal_release_adapter_list_lock);

static struct {
	struct dxgdriver *drv;
	const struct file_operations *resource_fops;
	struct vmbus_channel *channel;
	struct workqueue_struct *wq;

	struct mutex lock;
	struct sameframefd_slot slots[SAMEFRAMEFD_SLOTS];
} host = {
	.lock = __MUTEX_INITIALIZER(host.lock),
};

/* kref_put() calls the release function indirectly, so it gets ours. */
static void sameframefd_sr_release(struct kref *kref)
{
	static_call(sameframefd_sr_destroy)(kref);
}

static void sameframefd_complete(u64 transaction_id, s32 status, u64 token)
{
	struct dxgglobal *g = host.drv->dxgglobal;
	struct {
		struct sameframefd_ext_header ext;
		struct sameframefd_host_complete_msg cmd;
	} __packed msg = {};
	struct sameframefd_host_complete_msg *cmd = &msg.cmd;
	struct ntstatus result = {};
	void *buf = cmd;
	u32 size = sizeof(*cmd);
	int ret;

	if (g->vmbus_ver >= DXGK_VMBUS_INTERFACE_VERSION) {
		msg.ext.command_offset = sizeof(msg.ext);
		buf = &msg;
		size = sizeof(msg);
	}
	cmd->hdr.channel_type = DXGKVMB_VM_TO_HOST;
	cmd->hdr.command_type = DXGK_VMBCOMMAND_COMPLETETRANSACTION;
	cmd->status = status;
	cmd->transaction_id = transaction_id;
	cmd->data_size = sizeof(cmd->token);
	cmd->token = token;

	ret = static_call(sameframefd_channel_lock)();
	if (ret < 0)
		return;
	ret = static_call(sameframefd_send_sync_msg)(&g->channel, buf, size,
						&result, sizeof(result));
	static_call(sameframefd_channel_unlock)();
	if (ret < 0 || result.v)
		pr_warn("sameframefd: host share reply failed: %d, 0x%x\n", ret,
			result.v);
}

/* Takes out the slots whose time is up; the caller fputs them, outside
 * host.lock. Called with host.lock held. */
static unsigned int sameframefd_expire(struct file **expired)
{
	unsigned int i, n = 0;

	for (i = 0; i < SAMEFRAMEFD_SLOTS; i++) {
		struct sameframefd_slot *s = &host.slots[i];

		if (s->file && time_after(jiffies, s->expires)) {
			expired[n++] = s->file;
			s->file = NULL;
		}
	}
	return n;
}

static void sameframefd_put_files(struct file **files, unsigned int n)
{
	while (n--)
		fput(files[n]);
}

/* Drops the slots nobody claimed in time, and runs again while any are left,
 * so that a texture does not wait for the next share to be freed. */
static void sameframefd_reap(struct work_struct *work)
{
	struct file *expired[SAMEFRAMEFD_SLOTS];
	unsigned long next = 0;
	bool pending = false;
	unsigned int i, n;

	mutex_lock(&host.lock);
	n = sameframefd_expire(expired);
	for (i = 0; i < SAMEFRAMEFD_SLOTS; i++) {
		struct sameframefd_slot *s = &host.slots[i];

		if (s->file && (!pending || time_before(s->expires, next))) {
			next = s->expires;
			pending = true;
		}
	}
	mutex_unlock(&host.lock);
	sameframefd_put_files(expired, n);

	if (pending)
		schedule_delayed_work(to_delayed_work(work),
				      max_t(long, next - jiffies, 0) + 1);
}

static DECLARE_DELAYED_WORK(sameframefd_reaper, sameframefd_reap);

/*
 * Returns the token. Consumes @file. If every slot is taken, the share that
 * expires first makes room: it was completed, so closing it is right, and
 * failing the new one would leave the host's handle in doubt (whether the host
 * frees it on an error reply is not known).
 */
static u64 sameframefd_add(struct file *file)
{
	struct file *expired[SAMEFRAMEFD_SLOTS + 1];
	struct sameframefd_slot *slot = NULL;
	unsigned int i, n;
	u64 token;

	do
		token = get_random_u64();
	while (!token);

	mutex_lock(&host.lock);
	n = sameframefd_expire(expired);
	for (i = 0; i < SAMEFRAMEFD_SLOTS; i++) {
		struct sameframefd_slot *s = &host.slots[i];

		if (!s->file) {
			slot = s;
			break;
		}
		if (!slot || time_before(s->expires, slot->expires))
			slot = s;
	}
	if (slot->file) {
		pr_warn_ratelimited("sameframefd: all host share slots taken, dropping the oldest\n");
		expired[n++] = slot->file;
	}
	slot->token = token;
	slot->file = file;
	slot->expires = jiffies + SAMEFRAMEFD_TTL;
	mutex_unlock(&host.lock);

	sameframefd_put_files(expired, n);
	/* A no-op while the reaper is queued for an earlier slot. */
	schedule_delayed_work(&sameframefd_reaper, SAMEFRAMEFD_TTL + 1);
	return token;
}

/* dxgsharedresource_destroy() vfree()s what it holds. */
static void *sameframefd_vdup(const void *src, size_t len)
{
	void *p = vmalloc(len);

	if (p)
		memcpy(p, src, len);
	return p;
}

/* Copies the data after the packet header into @sr. Called with the adapter
 * list lock held, which keeps @sr->adapter alive. */
static s32 sameframefd_fill(struct dxgsharedresource *sr,
		       const struct sameframefd_host_dup *pkt, u32 len)
{
	const u8 *p = (const u8 *)(pkt + 1), *end = (const u8 *)pkt + len;
	size_t alloc_priv = 0;
	const u8 *allocs, *src;
	u8 *dst;
	u32 i;

	if (pkt->resource_priv_data_size > end - p ||
	    pkt->runtime_data_size > end - p - pkt->resource_priv_data_size)
		return STATUS_INVALID_PARAMETER;

	/* Size the allocations' private data first. */
	allocs = p + pkt->resource_priv_data_size + pkt->runtime_data_size;
	for (i = 0, src = allocs; i < pkt->num_allocations; i++) {
		const struct sameframefd_host_alloc *a = (const void *)src;

		if (sizeof(*a) > end - src ||
		    a->priv_data_size > end - src - sizeof(*a))
			return STATUS_INVALID_PARAMETER;
		alloc_priv += a->priv_data_size;
		src += sizeof(*a) + a->priv_data_size;
	}

	sr->host_shared_handle_nt.v = pkt->host_shared_handle;
	sr->host_shared_handle_nt_reference = 1;
	sr->sealed = 1;
	sr->resource_private_data_size = pkt->resource_priv_data_size;
	sr->runtime_private_data_size = pkt->runtime_data_size;
	sr->allocation_count = pkt->num_allocations;
	sr->alloc_private_data_size = alloc_priv;

	if (pkt->resource_priv_data_size) {
		sr->resource_private_data =
			sameframefd_vdup(p, pkt->resource_priv_data_size);
		if (!sr->resource_private_data)
			return STATUS_NO_MEMORY;
		p += pkt->resource_priv_data_size;
	}
	if (pkt->runtime_data_size) {
		sr->runtime_private_data = sameframefd_vdup(p, pkt->runtime_data_size);
		if (!sr->runtime_private_data)
			return STATUS_NO_MEMORY;
		p += pkt->runtime_data_size;
	}
	if (!pkt->num_allocations)
		return 0;

	sr->alloc_info = vzalloc(array_size(pkt->num_allocations,
					    sizeof(*sr->alloc_info)));
	if (!sr->alloc_info)
		return STATUS_NO_MEMORY;
	if (alloc_priv) {
		sr->alloc_private_data = vzalloc(alloc_priv);
		if (!sr->alloc_private_data)
			return STATUS_NO_MEMORY;
	}
	for (i = 0, dst = sr->alloc_private_data; i < pkt->num_allocations; i++) {
		const struct sameframefd_host_alloc *a = (const void *)p;

		p += sizeof(*a);
		sr->alloc_info[i].private_data_size = a->priv_data_size;
		memcpy(dst, p, a->priv_data_size);
		dst += a->priv_data_size;
		p += a->priv_data_size;
	}
	return 0;
}

static void sameframefd_share(struct work_struct *work)
{
	struct sameframefd_work *w = container_of(work, struct sameframefd_work, work);
	const struct sameframefd_host_dup *pkt = (const void *)w->data;
	struct dxgglobal *g = host.drv->dxgglobal;
	struct dxgsharedresource *sr = NULL;
	struct dxgadapter *adapter;
	struct file *file = NULL;
	s32 status = STATUS_INVALID_PARAMETER;
	u64 token = 0;

	if (w->len < sizeof(*pkt)) {
		pr_warn("sameframefd: host share packet of %u bytes is too short\n",
			w->len);
		goto out;
	}

	static_call(sameframefd_adapters_lock)(DXGLOCK_SHARED);
	list_for_each_entry(adapter, &g->adapter_list_head, adapter_list_entry) {
		if (adapter->host_adapter_luid.a != pkt->host_adapter_luid.a ||
		    adapter->host_adapter_luid.b != pkt->host_adapter_luid.b)
			continue;

		sr = static_call(sameframefd_sr_create)(adapter);
		if (!sr) {
			status = STATUS_NO_MEMORY;
			break;
		}
		status = sameframefd_fill(sr, pkt, w->len);
		break;
	}
	static_call(sameframefd_adapters_unlock)(DXGLOCK_SHARED);

	if (!sr) {
		pr_warn("sameframefd: host shared a resource of an unknown adapter %x:%x\n",
			pkt->host_adapter_luid.b, pkt->host_adapter_luid.a);
		goto out;
	}
	if (status) {
		pr_warn("sameframefd: cannot take the host's resource: 0x%x, packet of %u bytes\n",
			status, w->len);
		goto out;
	}

	/* The file takes over our reference on sr. */
	file = anon_inode_getfile("dxgresource", host.resource_fops, sr, 0);
	if (IS_ERR(file)) {
		status = STATUS_NO_MEMORY;
		goto out;
	}
	sr = NULL;

	token = sameframefd_add(file);
out:
	if (sr)
		kref_put(&sr->sresource_kref, sameframefd_sr_release);
	if (w->len >= sizeof(*pkt))
		sameframefd_complete(pkt->transaction_id, status, token);
	kfree(w);
}

/*
 * dxgkrnl reads the global channel with foreach_vmbus_pkt(), which gets each
 * packet from hv_pkt_iter_first() or __hv_pkt_iter_next(). Both return a
 * private copy of the packet (up to the channel's 128 KiB max_pkt_size), so a
 * return probe on each sees the packet right before dxgkrnl does and can change
 * the copy. __hv_pkt_iter_next() ends in hv_pkt_iter_first(), so a packet may
 * pass both probes; the second sees it rewritten and skips it.
 */
static int sameframefd_entry(struct kretprobe_instance *ri, struct pt_regs *regs)
{
	/* Non-zero skips the return probe, for every other channel. */
	return (void *)regs_get_kernel_argument(regs, 0) != host.channel;
}

static int sameframefd_packet(struct kretprobe_instance *ri, struct pt_regs *regs)
{
	struct vmpacket_descriptor *desc = (void *)regs_return_value(regs);
	struct dxgkvmb_command_host_to_vm *hdr;
	struct sameframefd_work *w;
	u32 len, offset;

	if (!desc)
		return 0;
	len = desc->len8 << 3;
	offset = desc->offset8 << 3;
	hdr = (void *)desc + offset;
	if (desc->type != VM_PKT_DATA_INBAND || offset > len ||
	    len - offset < sizeof(*hdr) ||
	    hdr->command_type != SAMEFRAMEFD_DUPLICATEHANDLE_HOST ||
	    len - offset > SAMEFRAMEFD_MAX_PACKET)
		return 0;

	w = kmalloc(struct_size(w, data, len - offset), GFP_ATOMIC);
	if (w) {
		INIT_WORK(&w->work, sameframefd_share);
		w->len = len - offset;
		memcpy(w->data, hdr, w->len);
		queue_work(host.wq, &w->work);
	}
	hdr->command_type = DXGK_VMBCOMMAND_SENDWNFNOTIFICATION;
	return 0;
}

static struct kretprobe sameframefd_first = {
	.kp.symbol_name = "hv_pkt_iter_first",
	.entry_handler = sameframefd_entry,
	.handler = sameframefd_packet,
};

static struct kretprobe sameframefd_next = {
	.kp.symbol_name = "__hv_pkt_iter_next",
	.entry_handler = sameframefd_entry,
	.handler = sameframefd_packet,
};

static struct kretprobe *sameframefd_probes[] = {
	&sameframefd_first,
	&sameframefd_next,
};

static long sameframefd_claim_token(struct sameframefd_claim __user *user)
{
	struct file *expired[SAMEFRAMEFD_SLOTS];
	struct file *shared = NULL;
	struct sameframefd_claim args;
	unsigned int i, n;
	int fd;

	if (copy_from_user(&args, user, sizeof(args)))
		return -EFAULT;
	if (args.pad)
		return -EINVAL;

	fd = get_unused_fd_flags(O_CLOEXEC);
	if (fd < 0)
		return fd;

	mutex_lock(&host.lock);
	n = sameframefd_expire(expired);
	for (i = 0; args.token && i < SAMEFRAMEFD_SLOTS; i++) {
		struct sameframefd_slot *s = &host.slots[i];

		if (s->file && s->token == args.token) {
			shared = s->file;
			s->file = NULL;
			break;
		}
	}
	mutex_unlock(&host.lock);
	sameframefd_put_files(expired, n);

	if (!shared) {
		put_unused_fd(fd);
		return -ENOENT;
	}
	args.fd = fd;
	if (copy_to_user(user, &args, sizeof(args))) {
		put_unused_fd(fd);
		fput(shared);
		return -EFAULT;
	}
	fd_install(fd, shared);
	return 0;
}

static long sameframefd_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	if (cmd != SAMEFRAMEFD_IOC_CLAIM)
		return -ENOTTY;
	return sameframefd_claim_token((struct sameframefd_claim __user *)arg);
}

static const struct file_operations sameframefd_fops = {
	.owner = THIS_MODULE,
	.unlocked_ioctl = sameframefd_ioctl,
	.llseek = noop_llseek,
};

static struct miscdevice sameframefd_device = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = "sameframefd",
	.fops = &sameframefd_fops,
	.mode = 0666,
};

/* Returns the address of @name, or 0 with an error logged. */
static unsigned long sameframefd_symbol(const char *name)
{
	unsigned long address = static_call(sameframefd_lookup)(name);

	if (!address)
		pr_err("sameframefd: kernel symbol %s is missing\n", name);
	return address;
}

#define sameframefd_bind(call, name) ({				\
	unsigned long __a = sameframefd_symbol(name);		\
	if (__a)						\
		static_call_update(call, (void *)__a);		\
	__a; })

static int sameframefd_resolve(void)
{
	struct kprobe kp = { .symbol_name = "kallsyms_lookup_name" };
	struct dxgglobal *g;
	int ret;

	ret = register_kprobe(&kp);
	if (ret < 0) {
		pr_err("sameframefd: cannot find kallsyms_lookup_name: %d\n", ret);
		return -ENODEV;
	}
	static_call_update(sameframefd_lookup, (void *)kp.addr);
	unregister_kprobe(&kp);

	host.drv = (void *)sameframefd_symbol("dxgdrv");
	host.resource_fops = (void *)sameframefd_symbol("dxg_resource_fops");
	if (!host.drv || !host.resource_fops ||
	    !sameframefd_bind(sameframefd_sr_create, "dxgsharedresource_create") ||
	    !sameframefd_bind(sameframefd_sr_destroy, "dxgsharedresource_destroy") ||
	    !sameframefd_bind(sameframefd_send_sync_msg, "dxgvmb_send_sync_msg") ||
	    !sameframefd_bind(sameframefd_channel_lock, "dxgglobal_acquire_channel_lock") ||
	    !sameframefd_bind(sameframefd_channel_unlock, "dxgglobal_release_channel_lock") ||
	    !sameframefd_bind(sameframefd_adapters_lock, "dxgglobal_acquire_adapter_list_lock") ||
	    !sameframefd_bind(sameframefd_adapters_unlock, "dxgglobal_release_adapter_list_lock"))
		return -ENODEV;

	/* The channel comes up when dxgkrnl probes its first adapter. */
	g = host.drv->dxgglobal;
	if (!g || !g->global_channel_initialized || !g->channel.channel) {
		pr_err("sameframefd: the dxgkrnl global channel is not ready\n");
		return -ENODEV;
	}
	host.channel = g->channel.channel;
	return 0;
}

/* Undoes the probes and everything their packets created. */
static void sameframefd_unhook(void)
{
	unsigned int i;

	/* Waits for handlers still running. */
	unregister_kretprobes(sameframefd_probes, ARRAY_SIZE(sameframefd_probes));
	/* Runs the work items left. */
	destroy_workqueue(host.wq);
	/* Nothing adds slots any more; the reaper may still re-arm itself. */
	cancel_delayed_work_sync(&sameframefd_reaper);
	for (i = 0; i < SAMEFRAMEFD_SLOTS; i++) {
		if (host.slots[i].file)
			fput(host.slots[i].file);
	}
}

static int __init sameframefd_init(void)
{
	int ret;

	host.wq = alloc_workqueue("sameframefd", WQ_UNBOUND, 0);
	if (!host.wq)
		return -ENOMEM;

	ret = sameframefd_resolve();
	if (ret)
		goto err_wq;

	ret = register_kretprobes(sameframefd_probes, ARRAY_SIZE(sameframefd_probes));
	if (ret < 0) {
		pr_err("sameframefd: cannot probe the VMBus ring: %d\n", ret);
		ret = -ENODEV;
		goto err_wq;
	}

	ret = misc_register(&sameframefd_device);
	if (ret) {
		pr_err("sameframefd: cannot register /dev/sameframefd: %d\n", ret);
		sameframefd_unhook();
		return ret;
	}
	return 0;

err_wq:
	destroy_workqueue(host.wq);
	return ret;
}

static void __exit sameframefd_exit(void)
{
	misc_deregister(&sameframefd_device);
	sameframefd_unhook();
}

module_init(sameframefd_init);
module_exit(sameframefd_exit);

MODULE_DESCRIPTION("D3D shared resources from the Windows host for WSL2");
MODULE_LICENSE("GPL");
