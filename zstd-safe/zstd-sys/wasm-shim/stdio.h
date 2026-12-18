#include <stddef.h>

#ifndef	_STDIO_H
#define	_STDIO_H	1

#define SEEK_SET 0
#define SEEK_CUR 1
#define SEEK_END 2

#define fprintf(expr, ...)
#define fflush(stream) 0
// There is no file to read: only ZSTD_seekable_initFile() reaches these, and
// it traps.
#define fseek(stream, offset, origin) (__builtin_trap(), 0)
#define fread(ptr, size, nmemb, stream) (__builtin_trap(), 0)

typedef struct FILE FILE;

#endif // _STDIO_H
