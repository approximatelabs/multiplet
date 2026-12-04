/* Test-process-only, one-shot fault. The ordinal is local to the named call.
 * With ordinal zero, count calls to discover the old implementation's sites. */
#include <errno.h>
#include <stdio.h>
#include <string.h>
static _Thread_local char df_name[128];
static _Thread_local int df_nth, df_seen, df_errno, df_fired, df_virtual;
static _Thread_local char df_events[1024];
const char *df_trace(void) { return df_events; }
static void df_record(const char *name) {
    if (df_virtual != 2) return;
    size_t used = strlen(df_events);
    snprintf(df_events + used, sizeof(df_events) - used, "%s%s", used ? " " : "", name);
}
void df_arm(const char *name, int nth, int error, int virtual_effects) {
    snprintf(df_name, sizeof(df_name), "%s", name);
    df_events[0] = 0;
    df_nth = nth; df_seen = df_fired = 0; df_errno = error; df_virtual = virtual_effects;
}
int df_disarm(void) {df_name[0] = 0; df_virtual = 0; return df_seen;}
int df_hit(void) {return df_fired;}
static int inject(const char *name) {
    if (!df_name[0] || strcmp(df_name,name)) return 0;
    if (++df_seen != df_nth) return 0;
    df_fired = 1;
    errno = df_errno;
    return 1;
}
