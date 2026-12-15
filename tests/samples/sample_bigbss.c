/* A huge BSS in a tiny program: the output of a relayout must not grow with
 * the virtual span between segments (gap report R3). */
char buf[256 * 1024 * 1024];

int main(void) { return (int)(buf[123] & 1); }
