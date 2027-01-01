/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */
#ifndef SAMEFRAMEFD_UAPI_H
#define SAMEFRAMEFD_UAPI_H

#include <linux/ioctl.h>
#include <linux/types.h>

/*
 * Trades the token the Windows host got from D3DKMTDuplicateHandle for a dxg
 * shared-resource fd. A token can be claimed once, within 10 s.
 */
struct sameframefd_claim {
	__u64 token;	/* in */
	__s32 fd;	/* out */
	__u32 pad;	/* must be 0 */
};

#define SAMEFRAMEFD_IOC_CLAIM _IOWR('W', 1, struct sameframefd_claim)

#endif
