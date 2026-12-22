/* CPU-only NVML stand-in. ABI/license reference: probe-abi.h and src/nvml/NOTICE. */
#include "probe-abi.h"
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sys/stat.h>

#ifndef OWNER_SCENARIO
#define OWNER_SCENARIO 0
#endif
static unsigned int scenario=OWNER_SCENARIO, calls, identities;
void mock_reset(unsigned int value) { scenario=value; calls=0; identities=0; }
unsigned int mock_calls(void) { return calls; }
unsigned long mock_layout(unsigned int field) {
    const unsigned long layout[] = {sizeof(nvmlDevice_t), sizeof(nvmlClockOffset_t), _Alignof(nvmlClockOffset_t),
        offsetof(nvmlClockOffset_t,type), offsetof(nvmlClockOffset_t,pstate), offsetof(nvmlClockOffset_t,clockOffsetMHz),
        offsetof(nvmlClockOffset_t,minClockOffsetMHz), offsetof(nvmlClockOffset_t,maxClockOffsetMHz),
        sizeof(nvmlPciInfo_t), offsetof(nvmlPciInfo_t,domain), offsetof(nvmlPciInfo_t,busId), NVML_GSP_FIRMWARE_VERSION_BUF_SIZE};
    return field < sizeof(layout)/sizeof(layout[0]) ? layout[field] : 0;
}

#ifndef MOCK_COUNT
#define MOCK_COUNT 1
#endif
static unsigned int device(nvmlDevice_t d) {
    ++calls;
    return d.handle == (void*)0x1234 || (MOCK_COUNT==2 && d.handle==(void*)0x1235) ? 0 : 2;
}
#ifdef OWNER_MOCK
#ifndef INIT_STATUS
#define INIT_STATUS 0
#endif
#ifndef SELECT_STATUS
#define SELECT_STATUS 0
#endif
#ifndef SHUTDOWN_STATUS
#define SHUTDOWN_STATUS 0
#endif
static void record(char value) { FILE *f=fopen(OWNER_LOG,"a"); if(f){fputc(value,f);fclose(f);} }
__attribute__((constructor)) static void loaded(void) { record('C'); }
__attribute__((destructor)) static void unloaded(void) { record('D'); }
nvmlReturn_t nvmlInit_v2(void) { record('I');return INIT_STATUS; }
nvmlReturn_t nvmlShutdown(void) { record('S');return SHUTDOWN_STATUS; }
nvmlReturn_t nvmlDeviceGetHandleByUUID(const char *uuid,nvmlDevice_t *device) {
    record('G');device->handle=SELECT_STATUS==999 ? 0 : (void*)0x1234;
    return SELECT_STATUS==999 ? 0 : SELECT_STATUS;
}
#else
nvmlReturn_t nvmlInit_v2(void) { _exit(91); }
nvmlReturn_t nvmlShutdown(void) { _exit(91); }
nvmlReturn_t nvmlDeviceGetHandleByUUID(const char *uuid,nvmlDevice_t *device) { _exit(91); }
#endif
nvmlReturn_t nvmlDeviceSetClockOffsets(nvmlDevice_t d,nvmlClockOffset_t *p) { _exit(92); }

#ifndef MOCK_DRIVER
#define MOCK_DRIVER "615.78.08"
#endif
nvmlReturn_t nvmlSystemGetDriverVersion(char *s,unsigned int n) {
    ++calls; ++identities;
#ifdef CHANGE_DURING_COLLECT
    if(identities==1)chmod(OWNER_OBJECT,0744);
#endif
    if(scenario==9){s[0]=(char)0xff;s[1]=0;return 0;}
    snprintf(s,n,"%s",scenario==10 && identities>1 ? "615.78.09" : MOCK_DRIVER);return 0;
}
nvmlReturn_t nvmlDeviceGetUUID(nvmlDevice_t d,char *s,unsigned int n) {
    if(device(d))return 2;
    if(d.handle==(void*)0x1235){snprintf(s,n,"GPU-second");return 0;}
    if(scenario==20){s[0]=0;return 0;}
    if(scenario==22){memset(s,'A',n);return 0;}
    snprintf(s,n,"GPU-12345678-1234-1234-1234-123456789abd");return 0;
}
nvmlReturn_t nvmlDeviceGetPciInfo_v3(nvmlDevice_t d,nvmlPciInfo_t *p) {
    if(device(d))return 2;memset(p,0,sizeof(*p));p->bus=1;p->pciDeviceId=0x2b8510de;
    snprintf(p->busId,sizeof(p->busId),"00000000:%02x:00.0",scenario==12 ? 2 : 1);return 0;
}
nvmlReturn_t nvmlDeviceGetMinorNumber(nvmlDevice_t d,unsigned int *p) {
    if(device(d))return 2;*p=scenario==11 && identities>1 ? 1 : 0;return 0;
}
nvmlReturn_t nvmlDeviceGetVbiosVersion(nvmlDevice_t d,char *s,unsigned int n) {
    if(device(d))return 2;snprintf(s,n,"98.02.2E.40.AC");return 0;
}
nvmlReturn_t nvmlDeviceGetArchitecture(nvmlDevice_t d,nvmlDeviceArchitecture_t *p) {
    if(device(d))return 2;*p=10;return 0;
}
nvmlReturn_t nvmlDeviceGetVirtualizationMode(nvmlDevice_t d,nvmlGpuVirtualizationMode_t *p) {
    if(device(d))return 2;*p=scenario==13 ? 1 : 0;return 0;
}
nvmlReturn_t nvmlDeviceGetMigMode(nvmlDevice_t d,unsigned int *a,unsigned int *b) {
    if(device(d))return 2;if(scenario==14 || (scenario==25 && identities>2))return 3;if(scenario==15)return 5;*a=*b=0;return 0;
}
nvmlReturn_t nvmlDeviceGetClockOffsets(nvmlDevice_t d,nvmlClockOffset_t *p) {
    if(device(d))return 2;if(scenario==6)return 0;
    p->clockOffsetMHz=p->type==NVML_CLOCK_MEM ? 2000 : 856;
    p->minClockOffsetMHz=-1000;p->maxClockOffsetMHz=p->type==NVML_CLOCK_MEM ? 3000 : 1000;
    if(scenario==3)p->type=(nvmlClockType_t)0xffffffff;
    if(scenario==4)p->pstate=(nvmlPstates_t)32;
    if(scenario==5)p->version=0;
    if(scenario==21)p->clockOffsetMHz=4000;
    return 0;
}
nvmlReturn_t nvmlDeviceGetPowerManagementLimit(nvmlDevice_t d,unsigned int *p) {
    if(device(d))return 2;if(scenario==1){*p=123;return 4;}*p=scenario==18 ? 0 : 575001;return 0;
}
nvmlReturn_t nvmlDeviceGetPowerManagementLimitConstraints(nvmlDevice_t d,unsigned int *a,unsigned int *b) {
    if(device(d))return 2;*a=400000;*b=scenario==19 ? 300000 : 600000;return 0;
}
nvmlReturn_t nvmlDeviceGetPowerManagementDefaultLimit(nvmlDevice_t d,unsigned int *p) {
    if(device(d))return 2;*p=575000;return 0;
}
nvmlReturn_t nvmlDeviceGetGspFirmwareMode(nvmlDevice_t d,unsigned int *a,unsigned int *b) {
    if(device(d))return 2;*a=scenario==16 ? 0 : 1;*b=scenario==17 ? 2 : (scenario==24 && identities>2 ? 0 : 1);return 0;
}
#ifndef OMIT_GSP
nvmlReturn_t nvmlDeviceGetGspFirmwareVersion(nvmlDevice_t d,char *s) {
    if(device(d))return 2;
    if(scenario==7){memset(s,'A',NVML_GSP_FIRMWARE_VERSION_BUF_SIZE);return 0;}
    if(scenario==8){s[0]=0;return 0;}
    snprintf(s,NVML_GSP_FIRMWARE_VERSION_BUF_SIZE,"%s",scenario==23 && identities>2 ? "615.78.09" : "615.78.08");return 0;
}
#endif

#ifdef OWNER_MOCK
nvmlReturn_t nvmlDeviceGetCount_v2(unsigned int *n) { *n=MOCK_COUNT;return 0; }
nvmlReturn_t nvmlDeviceGetHandleByIndex_v2(unsigned int i,nvmlDevice_t *d) {
    d->handle=i==0 ? (void*)0x1234 : (void*)0x1235;return i<MOCK_COUNT ? 0 : 2;
}
nvmlReturn_t nvmlDeviceGetIndex(nvmlDevice_t d,unsigned int *i) { *i=0;return device(d); }
nvmlReturn_t nvmlDeviceGetName(nvmlDevice_t d,char *s,unsigned int n) {
    snprintf(s,n,"Mock GPU");return device(d);
}
#endif
