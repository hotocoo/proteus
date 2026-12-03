/*
 * VK_LAYER_PROTEUS_fewer_round_trips: a Vulkan layer for the Android guest that answers some calls
 * without asking the host.
 *
 * Every Vulkan call that returns an answer is a trip from the guest to the host's renderer and
 * back. ANGLE (Android's GL on Vulkan) asks for the status of its oldest unfinished fence after
 * every submit; in Wuthering Waves that was a quarter of the game's render thread. This layer
 * keeps what it learnt about each fence:
 *  - a fence the driver called signaled (by vkGetFenceStatus or a successful vkWaitForFences) is
 *    signaled until it is reset, imported into, or used again;
 *  - a fence the driver called not ready is answered "not ready" again for NOT_READY_REUSE_NS
 *    without asking, which reads as the GPU finishing that much later.
 * Any other call that changes a fence's state forgets it. Nothing else is touched.
 *
 * Built freestanding (no NDK): see build.sh. Loaded on userdebug guests from
 * /data/local/debug/vulkan with `setprop debug.vulkan.layers VK_LAYER_PROTEUS_fewer_round_trips`.
 */
#define VK_NO_PROTOTYPES
#include <vulkan/vulkan.h>

#define LAYER_NAME "VK_LAYER_PROTEUS_fewer_round_trips"
#define LAYER_DESCRIPTION "Answers repeated fence status queries without a host round trip"
/* How long a "not ready" answer is reused. Each submit's work takes a fraction of this on the
 * host GPU; ANGLE only frees memory a little later when the answer is reused. */
#define NOT_READY_REUSE_NS 16000000LL
/* Fences remembered per device (open addressing; must be a power of two). ANGLE keeps a few
 * dozen in flight. */
#define FENCE_SLOTS 1024
/* Devices one process may have at once. */
#define MAX_DEVICES 16
#define MAX_INSTANCES 16
/* Queue dispatch keys remembered per device, in case the loader gives queues their own.
 * Far above the queue families a device has; the hooks answer VK_ERROR_DEVICE_LOST rather
 * than crash if even this fills. */
#define MAX_QUEUE_KEYS 64

/* --- the few libc functions used (bionic) --- */
struct timespec {
    long tv_sec;
    long tv_nsec;
};
int clock_gettime(int clock, struct timespec *ts);
void *calloc(unsigned long count, unsigned long size);
void free(void *ptr);
int strcmp(const char *a, const char *b);
#define CLOCK_MONOTONIC 1

static long long now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

/* --- Android's loader-layer interface (frameworks/native/vulkan/include/vulkan/
 *     vk_layer_interface.h); the device link differs from the Khronos loader's. --- */
typedef enum { LAYER_FUNCTION_LINK = 0 } LayerFunction;
typedef struct LayerInstanceLink {
    struct LayerInstanceLink *pNext;
    PFN_vkGetInstanceProcAddr pfnNextGetInstanceProcAddr;
} LayerInstanceLink;
typedef struct {
    VkStructureType sType;
    const void *pNext;
    LayerFunction function;
    union {
        LayerInstanceLink *pLayerInfo;
        void *pfnSetInstanceLoaderData;
    } u;
} LayerInstanceCreateInfo;
typedef struct {
    void *device_info;
    PFN_vkGetInstanceProcAddr pfnNextGetInstanceProcAddr;
} LayerDeviceInfo;
typedef struct {
    VkStructureType sType;
    const void *pNext;
    LayerFunction function;
    union {
        LayerDeviceInfo *pLayerInfo;
        void *pfnSetDeviceLoaderData;
    } u;
} LayerDeviceCreateInfo;

/* --- a spin lock: the critical sections are a few loads and stores --- */
typedef struct {
    int held;
} Lock;
static void lock(Lock *l) {
    while (__atomic_exchange_n(&l->held, 1, __ATOMIC_ACQUIRE))
        while (__atomic_load_n(&l->held, __ATOMIC_RELAXED))
            ;
}
static void unlock(Lock *l) { __atomic_store_n(&l->held, 0, __ATOMIC_RELEASE); }

/* --- what is known about a fence --- */
enum { UNKNOWN = 0, SIGNALED = 1, NOT_READY_AT = 2 };
typedef struct {
    VkFence fence; /* VK_NULL_HANDLE: free slot; TOMBSTONE: deleted */
    int state;
    long long when;
} FenceSlot;
#define TOMBSTONE ((VkFence)(~(uint64_t)0))

typedef struct {
    void *key; /* the loader's dispatch table, shared by the device and its queues */
    VkDevice device;
    PFN_vkGetDeviceProcAddr next_gdpa;
    PFN_vkDestroyDevice destroy_device;
    PFN_vkGetFenceStatus get_fence_status;
    PFN_vkWaitForFences wait_for_fences;
    PFN_vkResetFences reset_fences;
    PFN_vkDestroyFence destroy_fence;
    PFN_vkQueueSubmit queue_submit;
    PFN_vkQueueSubmit2 queue_submit2;
    PFN_vkQueueSubmit2 queue_submit2_khr;
    PFN_vkQueueBindSparse queue_bind_sparse;
    PFN_vkAcquireNextImageKHR acquire_next_image;
    PFN_vkAcquireNextImage2KHR acquire_next_image2;
    PFN_vkImportFenceFdKHR import_fence_fd;
    PFN_vkGetFenceFdKHR get_fence_fd;
    PFN_vkGetDeviceQueue get_device_queue;
    PFN_vkGetDeviceQueue2 get_device_queue2;
    void *queue_keys[MAX_QUEUE_KEYS];
    Lock lock;
    FenceSlot slots[FENCE_SLOTS];
} Device;

typedef struct {
    void *key;
    VkInstance instance;
    PFN_vkGetInstanceProcAddr next_gipa;
} Instance;

static Lock tables_lock;
static Instance *instances[MAX_INSTANCES];
static Device *devices[MAX_DEVICES];

static void *key_of(const void *dispatchable) { return *(void *const *)dispatchable; }

static Instance *find_instance(const void *dispatchable) {
    void *key = key_of(dispatchable);
    Instance *found = 0;
    lock(&tables_lock);
    for (int i = 0; i < MAX_INSTANCES; i++)
        if (instances[i] && instances[i]->key == key)
            found = instances[i];
    unlock(&tables_lock);
    return found;
}

static Device *find_device(const void *dispatchable) {
    void *key = key_of(dispatchable);
    Device *found = 0;
    lock(&tables_lock);
    for (int i = 0; i < MAX_DEVICES && !found; i++) {
        Device *d = devices[i];
        if (!d)
            continue;
        if (d->key == key)
            found = d;
        for (int q = 0; q < MAX_QUEUE_KEYS && !found; q++)
            if (d->queue_keys[q] == key)
                found = d;
    }
    unlock(&tables_lock);
    return found;
}

static void note_queue(Device *d, VkQueue queue) {
    if (!queue)
        return;
    void *key = key_of(queue);
    if (key == d->key)
        return;
    lock(&tables_lock);
    for (int q = 0; q < MAX_QUEUE_KEYS; q++) {
        if (d->queue_keys[q] == key)
            break;
        if (!d->queue_keys[q]) {
            d->queue_keys[q] = key;
            break;
        }
    }
    unlock(&tables_lock);
}

/* The slot for `fence`, or the free one where it would go; called with the device lock held.
 * Returns 0 when the table is full (the fence is then simply not remembered). */
static FenceSlot *slot_for(Device *d, VkFence fence, int create) {
    uint64_t h = (uint64_t)fence;
    h ^= h >> 29;
    h *= 0xbf58476d1ce4e5b9ULL;
    h ^= h >> 32;
    FenceSlot *reuse = 0;
    for (unsigned probe = 0; probe < FENCE_SLOTS; probe++) {
        FenceSlot *s = &d->slots[(h + probe) & (FENCE_SLOTS - 1)];
        if (s->fence == fence)
            return s;
        if (s->fence == TOMBSTONE && !reuse)
            reuse = s;
        if (s->fence == VK_NULL_HANDLE) {
            if (!create)
                return 0;
            if (!reuse)
                reuse = s;
            break;
        }
    }
    if (reuse && create) {
        reuse->fence = fence;
        reuse->state = UNKNOWN;
    }
    return create ? reuse : 0;
}

static void forget(Device *d, VkFence fence) {
    if (fence == VK_NULL_HANDLE)
        return;
    lock(&d->lock);
    FenceSlot *s = slot_for(d, fence, 0);
    if (s) {
        s->fence = TOMBSTONE;
        s->state = UNKNOWN;
    }
    unlock(&d->lock);
}

static void remember(Device *d, VkFence fence, int state, long long when) {
    lock(&d->lock);
    FenceSlot *s = slot_for(d, fence, 1);
    if (s) {
        s->state = state;
        s->when = when;
    }
    unlock(&d->lock);
}

/* --- fence calls --- */
static VKAPI_ATTR VkResult VKAPI_CALL GetFenceStatus(VkDevice device, VkFence fence) {
    Device *d = find_device(device);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    long long t = now_ns();
    lock(&d->lock);
    FenceSlot *s = slot_for(d, fence, 0);
    int state = s ? s->state : UNKNOWN;
    long long when = s ? s->when : 0;
    unlock(&d->lock);
    if (state == SIGNALED)
        return VK_SUCCESS;
    if (state == NOT_READY_AT && t - when < NOT_READY_REUSE_NS)
        return VK_NOT_READY;
    VkResult r = d->get_fence_status(device, fence);
    if (r == VK_SUCCESS)
        remember(d, fence, SIGNALED, t);
    else if (r == VK_NOT_READY)
        remember(d, fence, NOT_READY_AT, t);
    return r;
}

static VKAPI_ATTR VkResult VKAPI_CALL WaitForFences(VkDevice device, uint32_t count,
                                                    const VkFence *fences, VkBool32 wait_all,
                                                    uint64_t timeout) {
    Device *d = find_device(device);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    /* wait_all with every fence already known signaled needs no round trip: a fence stays
     * signaled until this layer sees it reset, imported, exported, or used again. */
    if (wait_all && count) {
        int all = 1;
        lock(&d->lock);
        for (uint32_t i = 0; all && i < count; i++) {
            FenceSlot *s = slot_for(d, fences[i], 0);
            all = s && s->state == SIGNALED;
        }
        unlock(&d->lock);
        if (all)
            return VK_SUCCESS;
    }
    VkResult r = d->wait_for_fences(device, count, fences, wait_all, timeout);
    /* With wait_all, success means every fence is signaled; otherwise only some are. */
    for (uint32_t i = 0; i < count; i++) {
        if (r == VK_SUCCESS && (wait_all || count == 1))
            remember(d, fences[i], SIGNALED, 0);
        else
            forget(d, fences[i]);
    }
    return r;
}

static VKAPI_ATTR VkResult VKAPI_CALL ResetFences(VkDevice device, uint32_t count,
                                                  const VkFence *fences) {
    Device *d = find_device(device);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    for (uint32_t i = 0; i < count; i++)
        forget(d, fences[i]);
    return d->reset_fences(device, count, fences);
}

static VKAPI_ATTR void VKAPI_CALL DestroyFence(VkDevice device, VkFence fence,
                                               const VkAllocationCallbacks *allocator) {
    Device *d = find_device(device);
    if (!d)
        return;
    forget(d, fence);
    d->destroy_fence(device, fence, allocator);
}

static VKAPI_ATTR VkResult VKAPI_CALL QueueSubmit(VkQueue queue, uint32_t count,
                                                  const VkSubmitInfo *submits, VkFence fence) {
    Device *d = find_device(queue);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    forget(d, fence);
    return d->queue_submit(queue, count, submits, fence);
}

static VKAPI_ATTR VkResult VKAPI_CALL QueueSubmit2(VkQueue queue, uint32_t count,
                                                   const VkSubmitInfo2 *submits, VkFence fence) {
    Device *d = find_device(queue);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    forget(d, fence);
    return d->queue_submit2(queue, count, submits, fence);
}

static VKAPI_ATTR VkResult VKAPI_CALL QueueSubmit2KHR(VkQueue queue, uint32_t count,
                                                      const VkSubmitInfo2 *submits,
                                                      VkFence fence) {
    Device *d = find_device(queue);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    forget(d, fence);
    return d->queue_submit2_khr(queue, count, submits, fence);
}

static VKAPI_ATTR VkResult VKAPI_CALL QueueBindSparse(VkQueue queue, uint32_t count,
                                                      const VkBindSparseInfo *binds,
                                                      VkFence fence) {
    Device *d = find_device(queue);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    forget(d, fence);
    return d->queue_bind_sparse(queue, count, binds, fence);
}

static VKAPI_ATTR VkResult VKAPI_CALL AcquireNextImageKHR(VkDevice device,
                                                          VkSwapchainKHR swapchain,
                                                          uint64_t timeout, VkSemaphore semaphore,
                                                          VkFence fence, uint32_t *index) {
    Device *d = find_device(device);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    forget(d, fence);
    return d->acquire_next_image(device, swapchain, timeout, semaphore, fence, index);
}

static VKAPI_ATTR VkResult VKAPI_CALL AcquireNextImage2KHR(VkDevice device,
                                                           const VkAcquireNextImageInfoKHR *info,
                                                           uint32_t *index) {
    Device *d = find_device(device);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    forget(d, info->fence);
    return d->acquire_next_image2(device, info, index);
}

static VKAPI_ATTR VkResult VKAPI_CALL ImportFenceFdKHR(VkDevice device,
                                                       const VkImportFenceFdInfoKHR *info) {
    Device *d = find_device(device);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    forget(d, info->fence);
    return d->import_fence_fd(device, info);
}

static VKAPI_ATTR VkResult VKAPI_CALL GetFenceFdKHR(VkDevice device,
                                                    const VkFenceGetFdInfoKHR *info, int *fd) {
    Device *d = find_device(device);
    if (!d)
        return VK_ERROR_DEVICE_LOST;
    forget(d, info->fence); /* exporting a sync fd resets the fence */
    return d->get_fence_fd(device, info, fd);
}

static VKAPI_ATTR void VKAPI_CALL GetDeviceQueue(VkDevice device, uint32_t family, uint32_t index,
                                                 VkQueue *queue) {
    Device *d = find_device(device);
    if (!d)
        return;
    d->get_device_queue(device, family, index, queue);
    note_queue(d, *queue);
}

static VKAPI_ATTR void VKAPI_CALL GetDeviceQueue2(VkDevice device, const VkDeviceQueueInfo2 *info,
                                                  VkQueue *queue) {
    Device *d = find_device(device);
    if (!d)
        return;
    d->get_device_queue2(device, info, queue);
    note_queue(d, *queue);
}

/* --- creation and the loader interface --- */
static VKAPI_ATTR VkResult VKAPI_CALL CreateInstance(const VkInstanceCreateInfo *info,
                                                     const VkAllocationCallbacks *allocator,
                                                     VkInstance *instance) {
    LayerInstanceCreateInfo *link = (LayerInstanceCreateInfo *)info->pNext;
    while (link && !(link->sType == VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO &&
                     link->function == LAYER_FUNCTION_LINK))
        link = (LayerInstanceCreateInfo *)link->pNext;
    if (!link)
        return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr next_gipa = link->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    link->u.pLayerInfo = link->u.pLayerInfo->pNext;
    PFN_vkCreateInstance create = (PFN_vkCreateInstance)next_gipa(VK_NULL_HANDLE, "vkCreateInstance");
    if (!create)
        return VK_ERROR_INITIALIZATION_FAILED;
    VkResult r = create(info, allocator, instance);
    if (r != VK_SUCCESS)
        return r;
    Instance *in = calloc(1, sizeof(Instance));
    if (in) {
        in->key = key_of(*instance);
        in->instance = *instance;
        in->next_gipa = next_gipa;
        lock(&tables_lock);
        for (int i = 0; i < MAX_INSTANCES; i++)
            if (!instances[i]) {
                instances[i] = in;
                in = 0;
                break;
            }
        unlock(&tables_lock);
    }
    if (in) {
        /* Unregistered: undo, so no instance ever runs unseen, could not make a device, and
         * would leak, un-destroyable, for the process's life. */
        free(in);
        PFN_vkDestroyInstance undo =
            (PFN_vkDestroyInstance)next_gipa(*instance, "vkDestroyInstance");
        if (undo)
            undo(*instance, allocator);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    return r;
}

static VKAPI_ATTR void VKAPI_CALL DestroyInstance(VkInstance instance,
                                                  const VkAllocationCallbacks *allocator) {
    Instance *in = find_instance(instance);
    if (!in)
        return;
    PFN_vkDestroyInstance destroy =
        (PFN_vkDestroyInstance)in->next_gipa(instance, "vkDestroyInstance");
    lock(&tables_lock);
    for (int i = 0; i < MAX_INSTANCES; i++)
        if (instances[i] == in)
            instances[i] = 0;
    unlock(&tables_lock);
    free(in);
    if (destroy)
        destroy(instance, allocator);
}

#define NEXT(d, name) ((void *)(d)->next_gdpa((d)->device, name))

static VKAPI_ATTR VkResult VKAPI_CALL CreateDevice(VkPhysicalDevice gpu,
                                                   const VkDeviceCreateInfo *info,
                                                   const VkAllocationCallbacks *allocator,
                                                   VkDevice *device) {
    LayerDeviceCreateInfo *link = (LayerDeviceCreateInfo *)info->pNext;
    while (link && !(link->sType == VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO &&
                     link->function == LAYER_FUNCTION_LINK))
        link = (LayerDeviceCreateInfo *)link->pNext;
    Instance *in = find_instance(gpu);
    if (!link || !in)
        return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr next_gipa = link->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    link->u.pLayerInfo = (LayerDeviceInfo *)link->u.pLayerInfo->device_info;
    PFN_vkCreateDevice create = (PFN_vkCreateDevice)next_gipa(in->instance, "vkCreateDevice");
    PFN_vkGetDeviceProcAddr next_gdpa =
        (PFN_vkGetDeviceProcAddr)next_gipa(in->instance, "vkGetDeviceProcAddr");
    if (!create || !next_gdpa)
        return VK_ERROR_INITIALIZATION_FAILED;
    VkResult r = create(gpu, info, allocator, device);
    if (r != VK_SUCCESS)
        return r;
    Device *d = calloc(1, sizeof(Device));
    if (!d) {
        /* The driver's device exists already: destroy it, or it leaks unseen. */
        PFN_vkDestroyDevice undo =
            (PFN_vkDestroyDevice)next_gdpa(*device, "vkDestroyDevice");
        if (undo)
            undo(*device, allocator);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    d->key = key_of(*device);
    d->device = *device;
    d->next_gdpa = next_gdpa;
    d->destroy_device = NEXT(d, "vkDestroyDevice");
    d->get_fence_status = NEXT(d, "vkGetFenceStatus");
    d->wait_for_fences = NEXT(d, "vkWaitForFences");
    d->reset_fences = NEXT(d, "vkResetFences");
    d->destroy_fence = NEXT(d, "vkDestroyFence");
    d->queue_submit = NEXT(d, "vkQueueSubmit");
    d->queue_submit2 = NEXT(d, "vkQueueSubmit2");
    d->queue_submit2_khr = NEXT(d, "vkQueueSubmit2KHR");
    d->queue_bind_sparse = NEXT(d, "vkQueueBindSparse");
    d->acquire_next_image = NEXT(d, "vkAcquireNextImageKHR");
    d->acquire_next_image2 = NEXT(d, "vkAcquireNextImage2KHR");
    d->import_fence_fd = NEXT(d, "vkImportFenceFdKHR");
    d->get_fence_fd = NEXT(d, "vkGetFenceFdKHR");
    d->get_device_queue = NEXT(d, "vkGetDeviceQueue");
    d->get_device_queue2 = NEXT(d, "vkGetDeviceQueue2");
    lock(&tables_lock);
    for (int i = 0; i < MAX_DEVICES; i++)
        if (!devices[i]) {
            devices[i] = d;
            d = 0;
            break;
        }
    unlock(&tables_lock);
    if (d) {
        /* Table full: undo, so no call of this device ever finds no Device. */
        d->destroy_device(*device, allocator);
        free(d);
        return VK_ERROR_TOO_MANY_OBJECTS;
    }
    return r;
}

static VKAPI_ATTR void VKAPI_CALL DestroyDevice(VkDevice device,
                                                const VkAllocationCallbacks *allocator) {
    Device *d = find_device(device);
    if (!d)
        return;
    lock(&tables_lock);
    for (int i = 0; i < MAX_DEVICES; i++)
        if (devices[i] == d)
            devices[i] = 0;
    unlock(&tables_lock);
    PFN_vkDestroyDevice destroy = d->destroy_device;
    free(d);
    destroy(device, allocator);
}

static const VkLayerProperties layer_properties = {
    LAYER_NAME, VK_MAKE_API_VERSION(0, 1, 3, 0), 1, LAYER_DESCRIPTION};

VKAPI_ATTR VkResult VKAPI_CALL vkEnumerateInstanceLayerProperties(uint32_t *count,
                                                                  VkLayerProperties *props) {
    if (!props) {
        *count = 1;
        return VK_SUCCESS;
    }
    if (*count < 1)
        return VK_INCOMPLETE;
    *count = 1;
    props[0] = layer_properties;
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkEnumerateDeviceLayerProperties(VkPhysicalDevice gpu,
                                                                uint32_t *count,
                                                                VkLayerProperties *props) {
    (void)gpu;
    return vkEnumerateInstanceLayerProperties(count, props);
}

VKAPI_ATTR VkResult VKAPI_CALL vkEnumerateInstanceExtensionProperties(
    const char *layer, uint32_t *count, VkExtensionProperties *props) {
    (void)props;
    if (!layer || strcmp(layer, LAYER_NAME))
        return VK_ERROR_LAYER_NOT_PRESENT;
    *count = 0;
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkEnumerateDeviceExtensionProperties(
    VkPhysicalDevice gpu, const char *layer, uint32_t *count, VkExtensionProperties *props) {
    (void)gpu;
    return vkEnumerateInstanceExtensionProperties(layer, count, props);
}

/* The device extension query as the instance chain sees it: asked about no layer (or another
 * layer), it is the driver's and lower layers' answer. */
static VKAPI_ATTR VkResult VKAPI_CALL EnumerateDeviceExtensionProperties(
    VkPhysicalDevice gpu, const char *layer, uint32_t *count, VkExtensionProperties *props) {
    if (layer && !strcmp(layer, LAYER_NAME)) {
        *count = 0;
        return VK_SUCCESS;
    }
    Instance *in = find_instance(gpu);
    PFN_vkEnumerateDeviceExtensionProperties next =
        in ? (PFN_vkEnumerateDeviceExtensionProperties)in->next_gipa(
                 in->instance, "vkEnumerateDeviceExtensionProperties")
           : 0;
    return next ? next(gpu, layer, count, props) : VK_ERROR_LAYER_NOT_PRESENT;
}

VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL vkGetDeviceProcAddr(VkDevice device, const char *name);

static PFN_vkVoidFunction device_function(const char *name) {
#define HOOK(fn)                                                                                   \
    if (!strcmp(name, "vk" #fn))                                                                   \
        return (PFN_vkVoidFunction)fn;
    HOOK(GetFenceStatus)
    HOOK(WaitForFences)
    HOOK(ResetFences)
    HOOK(DestroyFence)
    HOOK(QueueSubmit)
    HOOK(QueueSubmit2)
    HOOK(QueueSubmit2KHR)
    HOOK(QueueBindSparse)
    HOOK(AcquireNextImageKHR)
    HOOK(AcquireNextImage2KHR)
    HOOK(ImportFenceFdKHR)
    HOOK(GetFenceFdKHR)
    HOOK(DestroyDevice)
    HOOK(GetDeviceQueue)
    HOOK(GetDeviceQueue2)
#undef HOOK
    if (!strcmp(name, "vkGetDeviceProcAddr"))
        return (PFN_vkVoidFunction)vkGetDeviceProcAddr;
    return 0;
}

VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL vkGetDeviceProcAddr(VkDevice device, const char *name) {
    Device *d = find_device(device);
    if (!d)
        return 0;
    PFN_vkVoidFunction next = d->next_gdpa(device, name);
    PFN_vkVoidFunction mine = device_function(name);
    /* Only hook what the driver itself has, so an absent extension stays absent. */
    return next && mine ? mine : next;
}

VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL vkGetInstanceProcAddr(VkInstance instance,
                                                               const char *name) {
    if (!strcmp(name, "vkGetInstanceProcAddr"))
        return (PFN_vkVoidFunction)vkGetInstanceProcAddr;
    if (!strcmp(name, "vkCreateInstance"))
        return (PFN_vkVoidFunction)CreateInstance;
    if (!strcmp(name, "vkDestroyInstance"))
        return (PFN_vkVoidFunction)DestroyInstance;
    if (!strcmp(name, "vkCreateDevice"))
        return (PFN_vkVoidFunction)CreateDevice;
    if (!strcmp(name, "vkGetDeviceProcAddr"))
        return (PFN_vkVoidFunction)vkGetDeviceProcAddr;
    if (!strcmp(name, "vkEnumerateInstanceLayerProperties"))
        return (PFN_vkVoidFunction)vkEnumerateInstanceLayerProperties;
    if (!strcmp(name, "vkEnumerateInstanceExtensionProperties"))
        return (PFN_vkVoidFunction)vkEnumerateInstanceExtensionProperties;
    if (!strcmp(name, "vkEnumerateDeviceLayerProperties"))
        return (PFN_vkVoidFunction)vkEnumerateDeviceLayerProperties;
    if (!strcmp(name, "vkEnumerateDeviceExtensionProperties"))
        return (PFN_vkVoidFunction)EnumerateDeviceExtensionProperties;
    if (!instance)
        return 0;
    Instance *in = find_instance(instance);
    return in ? in->next_gipa(instance, name) : 0;
}
