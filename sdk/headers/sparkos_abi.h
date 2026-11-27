/*
 * SparkOS Official Userspace C ABI Header
 * Copyright (c) 2026 SparkOS Team
 */

#ifndef SPARKOS_ABI_H
#define SPARKOS_ABI_H

#include <stdint.h>

/* Canonical Syscall Numbers */
#define SYS_READ                0
#define SYS_EXIT                1
#define SYS_OPEN                2
#define SYS_CLOSE               3
#define SYS_WRITE               4
#define SYS_LSEEK               8
#define SYS_YIELD               9

#define SYS_SOCKET              10
#define SYS_CONNECT             11
#define SYS_SEND                12
#define SYS_RECV                13

#define SYS_FORK                14
#define SYS_EXEC                15
#define SYS_WAITPID             16

#define SYS_IPC_SEND            20
#define SYS_IPC_RECV            21
#define SYS_IOPERM              22
#define SYS_IPC_TRY_RECV        23
#define SYS_IPC_CREATE_ENDPOINT 24
#define SYS_IPC_BIND_IRQ        25
#define SYS_MAP_DMA             26
#define SYS_NET_SEND_FRAME      27
#define SYS_NET_RECV_FRAME      28
#define SYS_IPC_CANCEL          29
#define SYS_IPC_CREATE_SLOT     30

#define SYS_CREATE_SURFACE      31
#define SYS_PRESENT_SURFACE     32
#define SYS_DESTROY_SURFACE     33
#define SYS_CREATE_WINDOW       34
#define SYS_DESTROY_WINDOW      35
#define SYS_MOVE_WINDOW         36
#define SYS_MINIMIZE_WINDOW     37
#define SYS_RESTORE_WINDOW      38
#define SYS_POLL_EVENT          39

#define SYS_SETAFFINITY         40
#define SYS_GETAFFINITY         41
#define SYS_MKDIR               42
#define SYS_STAT                43
#define SYS_KILL                44
#define SYS_SIGACTION           45
#define SYS_SIGPROCMASK         46

/* Standard POSIX-aligned Negative Error Codes */
#define SPARK_OK                0
#define SPARK_EPERM            -1
#define SPARK_ENOENT           -2
#define SPARK_ESRCH            -3
#define SPARK_EINTR            -4
#define SPARK_EIO              -5
#define SPARK_EBADF            -9
#define SPARK_EAGAIN          -11
#define SPARK_ENOMEM          -12
#define SPARK_EACCES          -13
#define SPARK_EFAULT          -14
#define SPARK_EEXIST          -17
#define SPARK_EINVAL          -22
#define SPARK_ENOSYS          -38
#define SPARK_ETIMEDOUT      -110
#define SPARK_ECONNREFUSED   -111
#define SPARK_EQUOTA         -122

/* CPU Affinity Sentinel */
#define SPARK_AFFINITY_ANY   0xFFFFFFFFU

#endif /* SPARKOS_ABI_H */
