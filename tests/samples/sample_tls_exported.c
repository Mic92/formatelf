/* Exported TLS symbols: their st_value is an offset into the TLS block, and
 * 1024 ints cover every offset that is also an address in the first page. */
#define V(n) __thread volatile int tls_##n = 1;
#define V4(n) V(n##0) V(n##1) V(n##2) V(n##3)
#define V16(n) V4(n##0) V4(n##1) V4(n##2) V4(n##3)
#define V64(n) V16(n##0) V16(n##1) V16(n##2) V16(n##3)
#define V256(n) V64(n##0) V64(n##1) V64(n##2) V64(n##3)
V256(0) V256(1) V256(2) V256(3)

int main(int argc, char **argv) {
    (void)argv;
    tls_00000 = argc;
    return 0;
}
