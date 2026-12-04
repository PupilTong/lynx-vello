/* QuickJS core unit of the `bytecode-abi` feature: quickjs.c itself, compiled
   in its place, and accessors over the engine's own bytecode tables. */

#include "quickjs.c"

/* The format version `JS_WriteObject` writes and `JS_ReadObject` requires. */
int qjs_bytecode_abi_version(void) {
    return BC_VERSION;
}

/* The operand format names, indexed by `OPCodeFormat`. */
static const char *const qjs_bytecode_abi_formats[] = {
#define FMT(f) #f,
#include "quickjs-opcode.h"
};

/* The opcode names, indexed by `OPCodeEnum` as the enum is expanded: the
   opcodes of the final bytecode, short opcodes included, without the
   temporary ones. */
static const char *const qjs_bytecode_abi_opcode_names[OP_COUNT] = {
#define FMT(f)
#define DEF(id, size, n_pop, n_push, f) #id,
#define def(id, size, n_pop, n_push, f)
#include "quickjs-opcode.h"
};

int qjs_bytecode_abi_opcode_count(void) {
    return OP_COUNT;
}

/* The opcode whose byte in final bytecode is `byte`, below
   `qjs_bytecode_abi_opcode_count()`: its row of `opcode_info` as the
   bytecode reader looks it up (`short_opcode_info`). Answers its name. */
const char *qjs_bytecode_abi_opcode(int byte, uint8_t *size, uint8_t *pops,
                                    uint8_t *pushes, const char **format) {
    const JSOpCode *info = &short_opcode_info(byte);

    *size = info->size;
    *pops = info->n_pop;
    *pushes = info->n_push;
    *format = qjs_bytecode_abi_formats[info->fmt];
    return qjs_bytecode_abi_opcode_names[byte];
}

int qjs_bytecode_abi_atom_count(void) {
    return JS_ATOM_END;
}

/* The texts of the built-in atoms 1 to `JS_ATOM_END - 1`, in order, each
   ending in a NUL. */
const char *qjs_bytecode_abi_atom_texts(void) {
    return js_atom_init;
}

/* Writes the kind of each built-in atom below `count` into `kinds`, as a new
   runtime's atom table holds it: 0 for the null atom, then
   `JS_AtomGetKind` plus one (1 string, 2 symbol, 3 private symbol). Answers
   -1 when `count` is not `JS_ATOM_END` or the scratch runtime or context
   could not be made, 0 otherwise. */
int qjs_bytecode_abi_atom_kinds(uint8_t *kinds, int count) {
    JSRuntime *rt;
    JSContext *ctx;
    int i;

    if (count != JS_ATOM_END)
        return -1;
    rt = JS_NewRuntime();
    if (rt == NULL)
        return -1;
    ctx = JS_NewContextRaw(rt);
    if (ctx == NULL) {
        JS_FreeRuntime(rt);
        return -1;
    }
    kinds[0] = 0;
    for (i = 1; i < JS_ATOM_END; i++)
        kinds[i] = (uint8_t)JS_AtomGetKind(ctx, i) + 1;
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
    return 0;
}
