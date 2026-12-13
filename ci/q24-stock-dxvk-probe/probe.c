#define COBJMACROS
#define __USE_MINGW_ANSI_STDIO 0
#include <windows.h>
#include <d3d11.h>
#include <vulkan/vulkan_core.h>
#include <stdio.h>
#include <stdint.h>

static const GUID iid_surface = {0x5546cf8c,0x77e7,0x4341,{0xb0,0x5d,0x8d,0x4d,0x50,0x00,0xe7,0x7d}};
static const GUID iid_device1 = {0xe2ef5fa5,0xdc21,0x4af7,{0x90,0xc4,0xf6,0x7e,0xf6,0xa0,0x93,0x24}};

struct interop_device;
struct interop_surface;
struct surface_vtable {
    void *query, *retain;
    ULONG (STDMETHODCALLTYPE *release)(struct interop_surface *);
    HRESULT (STDMETHODCALLTYPE *device)(struct interop_surface *, struct interop_device **);
    HRESULT (STDMETHODCALLTYPE *image)(struct interop_surface *, VkImage *, VkImageLayout *, VkImageCreateInfo *);
};
struct interop_surface { const struct surface_vtable *ops; };
struct device_vtable {
    void *query, *retain;
    ULONG (STDMETHODCALLTYPE *release)(struct interop_device *);
    void (STDMETHODCALLTYPE *handles)(struct interop_device *, VkInstance *, VkPhysicalDevice *, VkDevice *);
    void *queue, *transition;
    void (STDMETHODCALLTYPE *flush)(struct interop_device *);
    void (STDMETHODCALLTYPE *lock)(struct interop_device *);
    void (STDMETHODCALLTYPE *unlock)(struct interop_device *);
    void (STDMETHODCALLTYPE *queue1)(struct interop_device *, VkQueue *, uint32_t *, uint32_t *);
};
struct interop_device { const struct device_vtable *ops; };

#define CHECK(test) do { if (!(test)) { fprintf(log, "FAIL line=%d\n", __LINE__); goto done; } } while (0)

static int probe(void)
{
    FILE *log = fopen("probe-pe.txt", "wb");
    if (!log) return 2;
    int status = 1;
    ID3D11Device *d3d = NULL;
    ID3D11Texture2D *texture = NULL;
    struct interop_surface *surface = NULL;
    struct interop_device *surface_device = NULL, *device = NULL;
    HMODULE vulkan = NULL;
    CHECK(sizeof(void *) == 4);
    CHECK(SUCCEEDED(D3D11CreateDevice(NULL,D3D_DRIVER_TYPE_HARDWARE,NULL,0,NULL,0,
                                     D3D11_SDK_VERSION,&d3d,NULL,NULL)));
    const D3D11_TEXTURE2D_DESC desc = {8,8,1,1,DXGI_FORMAT_R8G8B8A8_UNORM,{1,0},
                                     D3D11_USAGE_DEFAULT,D3D11_BIND_SHADER_RESOURCE,0,0};
    uint32_t pixels[64];
    for (unsigned i=0; i<64; ++i) pixels[i] = 0x5aa533ffu;
    const D3D11_SUBRESOURCE_DATA input = {pixels,8*4,0};
    CHECK(SUCCEEDED(ID3D11Device_CreateTexture2D(d3d,&desc,&input,&texture)));
    CHECK(SUCCEEDED(ID3D11Texture2D_QueryInterface(texture,&iid_surface,(void **)&surface)));
    CHECK(SUCCEEDED(ID3D11Device_QueryInterface(d3d,&iid_device1,(void **)&device)));
    CHECK(SUCCEEDED(surface->ops->device(surface,&surface_device)) && surface_device==device);
    VkImage image = VK_NULL_HANDLE;
    VkImageLayout layout = VK_IMAGE_LAYOUT_UNDEFINED;
    VkImageCreateInfo info = {.sType=VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO};
    CHECK(SUCCEEDED(surface->ops->image(surface,&image,&layout,&info)));
    const VkImageUsageFlags transfer = VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT;
    CHECK(image && info.imageType==VK_IMAGE_TYPE_2D && info.format==VK_FORMAT_R8G8B8A8_UNORM &&
          info.extent.width==8 && info.extent.height==8 && info.extent.depth==1 &&
          info.mipLevels==1 && info.arrayLayers==1 && info.samples==VK_SAMPLE_COUNT_1_BIT &&
          (info.usage & transfer)==transfer && layout!=VK_IMAGE_LAYOUT_UNDEFINED);
    VkInstance instance = VK_NULL_HANDLE;
    VkPhysicalDevice physical = VK_NULL_HANDLE;
    VkDevice vk_device = VK_NULL_HANDLE;
    VkQueue queue = VK_NULL_HANDLE, same_queue = VK_NULL_HANDLE;
    uint32_t index, family;
    device->ops->handles(device,&instance,&physical,&vk_device);
    device->ops->queue1(device,&queue,&index,&family);
    CHECK(instance && physical && vk_device && queue);
    vulkan = LoadLibraryW(L"vulkan-1.dll");
    CHECK(vulkan);
    PFN_vkGetInstanceProcAddr gipa = (PFN_vkGetInstanceProcAddr)(void *)GetProcAddress(vulkan,"vkGetInstanceProcAddr");
    CHECK(gipa);
    PFN_vkGetDeviceProcAddr gdpa = (PFN_vkGetDeviceProcAddr)gipa(instance,"vkGetDeviceProcAddr");
    CHECK(gdpa);
    PFN_vkGetDeviceQueue get_queue = (PFN_vkGetDeviceQueue)gdpa(vk_device,"vkGetDeviceQueue");
    PFN_vkSetDebugUtilsObjectNameEXT name = (PFN_vkSetDebugUtilsObjectNameEXT)gdpa(vk_device,"vkSetDebugUtilsObjectNameEXT");
    CHECK(get_queue && name);
    get_queue(vk_device,family,index,&same_queue);
    CHECK(same_queue==queue);
    char message[96];
    sprintf(message,"Q24_STOCK_DXVK_V1:%u:%u:%u:%u",(unsigned)layout,family,index,info.usage);
    const VkDebugUtilsObjectNameInfoEXT marker = {.sType=VK_STRUCTURE_TYPE_DEBUG_UTILS_OBJECT_NAME_INFO_EXT,
         .objectType=VK_OBJECT_TYPE_IMAGE,.objectHandle=(uint64_t)image,.pObjectName=message};
    fprintf(log,"PE32 image=%08x%08x layout=%u usage=%u family=%u index=%u queue_matches=1\n",
            (unsigned)(image>>32),(unsigned)image,(unsigned)layout,info.usage,family,index);
    fflush(log);
    device->ops->flush(device);
    device->ops->lock(device);
    VkResult rc = name(vk_device,&marker);
    device->ops->unlock(device);
    fprintf(log,"PE32 marker_vk=%d\n",rc);
    CHECK(rc==VK_SUCCESS);
    status = 0;
done:
    if (vulkan) FreeLibrary(vulkan);
    if (surface_device) surface_device->ops->release(surface_device);
    if (surface) surface->ops->release(surface);
    if (device) device->ops->release(device);
    if (texture) ID3D11Texture2D_Release(texture);
    if (d3d) ID3D11Device_Release(d3d);
    if (!status) fprintf(log,"PE32_EXIT_READY\n");
    fclose(log);
    return status;
}

void mainCRTStartup(void)
{
    ExitProcess(probe());
}
