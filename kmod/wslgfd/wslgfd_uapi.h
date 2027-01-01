/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */
#ifndef WSLGFD_UAPI_H
#define WSLGFD_UAPI_H

#include <linux/ioctl.h>
#include <linux/types.h>

/*
 * Trades the token the Windows host got from D3DKMTDuplicateHandle for a dxg
 * shared-resource fd. A token can be claimed once, within 10 s.
 */
struct wslgfd_claim {
	__u64 token;	/* in */
	__s32 fd;	/* out */
	__u32 pad;	/* must be 0 */
};

#define WSLGFD_IOC_CLAIM _IOWR('W', 1, struct wslgfd_claim)

#endif
