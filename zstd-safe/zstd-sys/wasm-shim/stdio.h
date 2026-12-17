#include <stddef.h>

#ifndef	_STDIO_H
#define	_STDIO_H	1

#define	SEEK_SET    0
#define	SEEK_CUR    1
#define	SEEK_END    2

#define fprintf(expr, ...)
#define	fflush(a1) 0
#define	fseek(a1, a2, a3) (__builtin_unreachable(), 0)
#define	fread(a1, a2, a3, a4) (__builtin_unreachable(), 0)

typedef void* FILE;

#endif // _STDIO_H

