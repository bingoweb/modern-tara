#include "config.h"
extern "C" int printf(const char *, ...);
int *pointer() { return 0; } // NOLINT(modernize-use-nullptr)
void show() { printf("%d\n", ANSWER); }
