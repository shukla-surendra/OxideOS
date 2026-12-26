# sharedtest: a dynamically linked program with its test libraries inside.
#   make CC=x86_64-linux-musl-gcc OUT=../bin

CC  ?= x86_64-linux-musl-gcc
OUT ?= ../bin
B   := $(OUT)/sharedtest.d

CFLAGS := -O2 -Wall
# The test writes the libraries to /tmp, so that is where they are looked up.
RPATH  := -Wl,-rpath,/tmp
# Next to the program itself, wherever that is.
ORIGIN := -Wl,-rpath,'$$ORIGIN'
# On Ubuntu gcc is not told by musl-gcc which dynamic linker programs use.
LDSO   := -Wl,-dynamic-linker,/lib/ld-musl-x86_64.so.1

$(OUT)/sharedtest.elf: sharedtest.c $(B)/libplugin.so $(B)/prog-pie $(B)/prog-fixed
	$(CC) $(CFLAGS) -fPIE -pie $(LDSO) -Wa,-I$(B) -o $@ $<

$(B)/libshared.so: lib.c lib.h Makefile
	mkdir -p $(B)
	$(CC) $(CFLAGS) -fPIC -shared -Wl,-soname,libshared.so -o $@ lib.c

$(B)/libplugin.so: plugin.c $(B)/libshared.so
	$(CC) $(CFLAGS) -fPIC -shared $(RPATH) -o $@ plugin.c -L$(B) -lshared

$(B)/prog-pie: prog.c $(B)/libshared.so
	$(CC) $(CFLAGS) -fPIE -pie $(LDSO) $(RPATH) -o $@ prog.c -L$(B) -lshared

$(B)/prog-fixed: prog.c $(B)/libshared.so
	$(CC) $(CFLAGS) -fno-pie -no-pie $(LDSO) $(ORIGIN) -o $@ prog.c -L$(B) -lshared
