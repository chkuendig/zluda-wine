#include <vulkan/vk_layer.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static PFN_vkGetInstanceProcAddr down_instance;
static PFN_vkGetDeviceProcAddr down_device;
static PFN_GetPhysicalDeviceProcAddr down_physical;
static PFN_vkSetDeviceLoaderData set_loader_data;
static VkInstance instance;
static VkPhysicalDevice physical;
static VkDevice device;
static VkImage image;
static VkImageUsageFlags usage;
static uint32_t queue_count;
static VkDeviceQueueCreateInfo queues[16];
static int fd_enabled, dma_enabled;

static int has_extension(const VkDeviceCreateInfo *ci, const char *name)
{
    for (uint32_t i=0; i<ci->enabledExtensionCount; ++i)
        if (!strcmp(ci->ppEnabledExtensionNames[i],name)) return 1;
    return 0;
}

static VKAPI_ATTR VkResult VKAPI_CALL create_instance(const VkInstanceCreateInfo *ci,
        const VkAllocationCallbacks *a, VkInstance *out)
{
    const VkBaseInStructure *chain = ci->pNext;
    while (chain && (chain->sType!=VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO ||
            ((const VkLayerInstanceCreateInfo *)chain)->function!=VK_LAYER_LINK_INFO)) chain=chain->pNext;
    if (!chain || instance) return VK_ERROR_INITIALIZATION_FAILED;
    VkLayerInstanceCreateInfo *info = (VkLayerInstanceCreateInfo *)chain;
    down_instance=info->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    down_physical=info->u.pLayerInfo->pfnNextGetPhysicalDeviceProcAddr;
    info->u.pLayerInfo=info->u.pLayerInfo->pNext;
    PFN_vkCreateInstance next=(PFN_vkCreateInstance)down_instance(NULL,"vkCreateInstance");
    VkResult rc=next(ci,a,out);
    if (rc==VK_SUCCESS) instance=*out;
    return rc;
}

static VKAPI_ATTR VkResult VKAPI_CALL create_device(VkPhysicalDevice pd, const VkDeviceCreateInfo *ci,
        const VkAllocationCallbacks *a, VkDevice *out)
{
    VkLayerDeviceCreateInfo *link=NULL;
    for (const VkBaseInStructure *p=ci->pNext; p; p=p->pNext) {
        if (p->sType!=VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO) continue;
        VkLayerDeviceCreateInfo *item=(VkLayerDeviceCreateInfo *)p;
        if (item->function==VK_LAYER_LINK_INFO) link=item;
        if (item->function==VK_LOADER_DATA_CALLBACK) set_loader_data=item->u.pfnSetDeviceLoaderData;
    }
    if (!link || device || ci->queueCreateInfoCount>16) return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr gipa=link->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    down_device=link->u.pLayerInfo->pfnNextGetDeviceProcAddr;
    link->u.pLayerInfo=link->u.pLayerInfo->pNext;
    PFN_vkCreateDevice next=(PFN_vkCreateDevice)gipa(instance,"vkCreateDevice");
    VkResult rc=next(pd,ci,a,out);
    if (rc==VK_SUCCESS) {
        device=*out;
        physical=pd;
        queue_count=ci->queueCreateInfoCount;
        memcpy(queues,ci->pQueueCreateInfos,queue_count*sizeof(queues[0]));
        fd_enabled=has_extension(ci,VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME);
        dma_enabled=has_extension(ci,VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME);
    }
    return rc;
}

static VKAPI_ATTR VkResult VKAPI_CALL create_image(VkDevice d, const VkImageCreateInfo *ci,
        const VkAllocationCallbacks *a, VkImage *out)
{
    PFN_vkCreateImage next=(PFN_vkCreateImage)down_device(d,"vkCreateImage");
    VkResult rc=next(d,ci,a,out);
    if (rc==VK_SUCCESS && d==device && ci->imageType==VK_IMAGE_TYPE_2D &&
        ci->format==VK_FORMAT_R8G8B8A8_UNORM && ci->extent.width==8 && ci->extent.height==8 &&
        ci->extent.depth==1 && ci->mipLevels==1 && ci->arrayLayers==1 && ci->samples==VK_SAMPLE_COUNT_1_BIT) {
        image=*out;
        usage=ci->usage;
    }
    return rc;
}

#define DEV(name) PFN_##name name=(PFN_##name)down_device(device,#name)
#define INS(name) PFN_##name name=(PFN_##name)down_instance(instance,#name)
#define STEP(label, expr) do { rc=(expr); if (rc!=VK_SUCCESS) { fprintf(log,"FAIL %s vk=%d\n",label,rc); goto done; } } while (0)

static VkResult try_buffer(FILE *log, VkQueue queue, uint32_t family, VkImageLayout layout,
        VkDeviceSize bytes, VkExternalMemoryHandleTypeFlagBits type)
{
    INS(vkGetPhysicalDeviceMemoryProperties);
    DEV(vkCreateBuffer); DEV(vkDestroyBuffer); DEV(vkGetBufferMemoryRequirements);
    DEV(vkAllocateMemory); DEV(vkFreeMemory); DEV(vkBindBufferMemory); DEV(vkGetMemoryFdKHR);
    DEV(vkCreateCommandPool); DEV(vkDestroyCommandPool); DEV(vkAllocateCommandBuffers);
    DEV(vkBeginCommandBuffer); DEV(vkEndCommandBuffer); DEV(vkCmdPipelineBarrier); DEV(vkCmdCopyImageToBuffer);
    DEV(vkCreateFence); DEV(vkDestroyFence); DEV(vkQueueSubmit); DEV(vkWaitForFences); DEV(vkMapMemory); DEV(vkUnmapMemory);
    const VkBufferUsageFlags transfer=VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT;
    VkExternalMemoryBufferCreateInfo ext={.sType=VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO,.handleTypes=type};
    VkBufferCreateInfo ci={.sType=VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,.pNext=type?&ext:NULL,.size=bytes,.usage=transfer};
    VkBuffer buffer=VK_NULL_HANDLE;
    VkDeviceMemory memory=VK_NULL_HANDLE;
    VkCommandPool pool=VK_NULL_HANDLE;
    VkFence fence=VK_NULL_HANDLE;
    int fd=-1;
    VkResult rc;
    STEP("CreateBuffer",vkCreateBuffer(device,&ci,NULL,&buffer));
    VkMemoryRequirements req;
    VkPhysicalDeviceMemoryProperties props;
    vkGetBufferMemoryRequirements(device,buffer,&req);
    vkGetPhysicalDeviceMemoryProperties(physical,&props);
    const VkMemoryPropertyFlags required=VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT |
        VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
    uint32_t index=0;
    while (index<props.memoryTypeCount && (!(req.memoryTypeBits & (1u<<index)) ||
        (props.memoryTypes[index].propertyFlags & required)!=required)) ++index;
    fprintf(log,"BUFFER bytes=%" PRIu64 " alloc=%" PRIu64 " bits=%x index=%u type=%u\n",
            bytes,req.size,req.memoryTypeBits,index,type);
    if (index==props.memoryTypeCount) { rc=VK_ERROR_FEATURE_NOT_PRESENT; goto done; }
    VkMemoryDedicatedAllocateInfo dedicated={.sType=VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,.buffer=buffer};
    VkExportMemoryAllocateInfo export={.sType=VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,.pNext=&dedicated,.handleTypes=type};
    VkMemoryAllocateInfo alloc={.sType=VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,.pNext=type?&export:NULL,
                                .allocationSize=req.size,.memoryTypeIndex=index};
    STEP("AllocateMemory",vkAllocateMemory(device,&alloc,NULL,&memory));
    STEP("BindBufferMemory",vkBindBufferMemory(device,buffer,memory,0));
    if (type) {
        VkMemoryGetFdInfoKHR fd_info={.sType=VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,.memory=memory,.handleType=type};
        STEP("GetMemoryFd",vkGetMemoryFdKHR(device,&fd_info,&fd));
        struct stat st;
        if (fd<0 || fstat(fd,&st)<0) { rc=VK_ERROR_INVALID_EXTERNAL_HANDLE; goto done; }
        fprintf(log,"EXPORT bytes=%" PRIu64 " alloc=%" PRIu64 " flags=%x type=%u fd_valid=1\n",
                bytes,req.size,props.memoryTypes[index].propertyFlags,type);
        goto done;
    }
    VkCommandPoolCreateInfo pool_info={.sType=VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,.queueFamilyIndex=family};
    STEP("CreateCommandPool",vkCreateCommandPool(device,&pool_info,NULL,&pool));
    VkCommandBufferAllocateInfo cmd_info={.sType=VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool=pool,.level=VK_COMMAND_BUFFER_LEVEL_PRIMARY,.commandBufferCount=1};
    VkCommandBuffer cmd;
    STEP("AllocateCommandBuffers",vkAllocateCommandBuffers(device,&cmd_info,&cmd));
    if (set_loader_data) STEP("SetDeviceLoaderData",set_loader_data(device,cmd));
    VkCommandBufferBeginInfo begin={.sType=VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags=VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    STEP("BeginCommandBuffer",vkBeginCommandBuffer(cmd,&begin));
    VkImageMemoryBarrier img={.sType=VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask=VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT,
        .dstAccessMask=VK_ACCESS_TRANSFER_READ_BIT,.oldLayout=layout,.newLayout=VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
        .srcQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED,.dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED,
        .image=image,.subresourceRange={VK_IMAGE_ASPECT_COLOR_BIT,0,1,0,1}};
    vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,VK_PIPELINE_STAGE_TRANSFER_BIT,0,0,NULL,0,NULL,1,&img);
    VkBufferImageCopy copy={.imageSubresource={VK_IMAGE_ASPECT_COLOR_BIT,0,0,1},.imageExtent={8,8,1}};
    vkCmdCopyImageToBuffer(cmd,image,img.newLayout,buffer,1,&copy);
    img.oldLayout=img.newLayout;
    img.newLayout=layout;
    img.srcAccessMask=VK_ACCESS_TRANSFER_READ_BIT;
    img.dstAccessMask=VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT;
    VkBufferMemoryBarrier host={.sType=VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER,
        .srcAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT,.dstAccessMask=VK_ACCESS_HOST_READ_BIT,
        .srcQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED,.dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED,
        .buffer=buffer,.size=bytes};
    vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_TRANSFER_BIT,VK_PIPELINE_STAGE_ALL_COMMANDS_BIT|VK_PIPELINE_STAGE_HOST_BIT,
                         0,0,NULL,1,&host,1,&img);
    STEP("EndCommandBuffer",vkEndCommandBuffer(cmd));
    VkFenceCreateInfo fence_info={.sType=VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    STEP("CreateFence",vkCreateFence(device,&fence_info,NULL,&fence));
    VkSubmitInfo submit={.sType=VK_STRUCTURE_TYPE_SUBMIT_INFO,.commandBufferCount=1,.pCommandBuffers=&cmd};
    STEP("QueueSubmit",vkQueueSubmit(queue,1,&submit,fence));
    rc=vkWaitForFences(device,1,&fence,VK_TRUE,5000000000ull);
    if (rc!=VK_SUCCESS) {
        fprintf(log,"FAIL ReadbackFence vk=%d\n",rc);
        return rc;
    }
    void *mapped=NULL;
    STEP("MapMemory",vkMapMemory(device,memory,0,bytes,0,&mapped));
    uint32_t wrong=0;
    for (uint32_t i=0; i<64; ++i) wrong+=((const uint32_t *)mapped)[i]!=0x5aa533ffu;
    vkUnmapMemory(device,memory);
    fprintf(log,"COPY pixels=64 wrong=%u restored_layout=%u\n",wrong,layout);
    rc=wrong?VK_ERROR_VALIDATION_FAILED_EXT:VK_SUCCESS;
done:
    if (fd>=0) close(fd);
    if (fence) vkDestroyFence(device,fence,NULL);
    if (pool) vkDestroyCommandPool(device,pool,NULL);
    if (buffer) vkDestroyBuffer(device,buffer,NULL);
    if (memory) vkFreeMemory(device,memory,NULL);
    return rc;
}

static VKAPI_ATTR VkResult VKAPI_CALL name_object(VkDevice d, const VkDebugUtilsObjectNameInfoEXT *info)
{
    uint32_t layout, family, index, pe_usage;
    char tail;
    if (!info->pObjectName || strncmp(info->pObjectName,"Q24_STOCK_DXVK_V1:",18)) {
        PFN_vkSetDebugUtilsObjectNameEXT next=(PFN_vkSetDebugUtilsObjectNameEXT)down_device(d,"vkSetDebugUtilsObjectNameEXT");
        return next?next(d,info):VK_ERROR_EXTENSION_NOT_PRESENT;
    }
    const char *path=getenv("Q24_PROBE_LOG");
    FILE *log=path?fopen(path,"wx"):NULL;
    if (!log) return VK_ERROR_INITIALIZATION_FAILED;
    setvbuf(log,NULL,_IOLBF,0);
    VkResult rc=VK_ERROR_VALIDATION_FAILED_EXT;
    if (sscanf(info->pObjectName,"Q24_STOCK_DXVK_V1:%u:%u:%u:%u%c",&layout,&family,&index,&pe_usage,&tail)!=4 ||
        d!=device || info->objectType!=VK_OBJECT_TYPE_IMAGE || info->objectHandle!=(uintptr_t)image ||
        usage!=pe_usage || (usage&3)!=3 || !layout) goto done;
    uint32_t i=0;
    while (i<queue_count && (queues[i].queueFamilyIndex!=family || queues[i].flags || queues[i].queueCount<=index)) ++i;
    if (i==queue_count) goto done;
    DEV(vkGetDeviceQueue);
    VkQueue queue=VK_NULL_HANDLE;
    vkGetDeviceQueue(device,family,index,&queue);
    if (!queue) goto done;
    INS(vkGetPhysicalDeviceProperties2);
    VkPhysicalDevicePCIBusInfoPropertiesEXT pci={.sType=VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PCI_BUS_INFO_PROPERTIES_EXT};
    VkPhysicalDeviceProperties2 prop={.sType=VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,.pNext=&pci};
    vkGetPhysicalDeviceProperties2(physical,&prop);
    fprintf(log,"NATIVE image=%" PRIx64 " layout=%u usage=%u family=%u index=%u bdf=%04x:%02x:%02x.%x fd=%d dma=%d\n",
            info->objectHandle,layout,usage,family,index,pci.pciDomain,pci.pciBus,pci.pciDevice,pci.pciFunction,fd_enabled,dma_enabled);
    if (!(pci.pciDomain || pci.pciBus || pci.pciDevice || pci.pciFunction)) goto done;
    STEP("LayoutCopy",try_buffer(log,queue,family,layout,256,0));
    DEV(vkGetMemoryFdKHR);
    if (!fd_enabled || !vkGetMemoryFdKHR) { rc=VK_ERROR_EXTENSION_NOT_PRESENT; goto done; }
    INS(vkGetPhysicalDeviceExternalBufferProperties);
    const VkExternalMemoryHandleTypeFlagBits choices[]={VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
                                                        VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT};
    VkExternalMemoryHandleTypeFlagBits chosen=0;
    for (unsigned j=0; j<2; ++j) {
        if (j==0 && !dma_enabled) continue;
        VkPhysicalDeviceExternalBufferInfo query={.sType=VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_BUFFER_INFO,
          .usage=VK_BUFFER_USAGE_TRANSFER_SRC_BIT|VK_BUFFER_USAGE_TRANSFER_DST_BIT,.handleType=choices[j]};
        VkExternalBufferProperties props={.sType=VK_STRUCTURE_TYPE_EXTERNAL_BUFFER_PROPERTIES};
        vkGetPhysicalDeviceExternalBufferProperties(physical,&query,&props);
        fprintf(log,"EXTERNAL type=%u features=%x\n",choices[j],props.externalMemoryProperties.externalMemoryFeatures);
        if (props.externalMemoryProperties.externalMemoryFeatures&VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT) {
            chosen=choices[j]; break;
        }
    }
    if (!chosen) { rc=VK_ERROR_INVALID_EXTERNAL_HANDLE; goto done; }
    for (VkDeviceSize size=65536; size<=4194304; size*=size==65536?16:4)
        STEP("NativeExport",try_buffer(log,queue,family,layout,size,chosen));
done:
    fprintf(log,"NATIVE_EXIT vk=%d\n",rc);
    fclose(log);
    return rc;
}

static VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL get_device(VkDevice d, const char *name)
{
    if (!strcmp(name,"vkGetDeviceProcAddr")) return (PFN_vkVoidFunction)get_device;
    if (!strcmp(name,"vkCreateImage")) return (PFN_vkVoidFunction)create_image;
    if (!strcmp(name,"vkSetDebugUtilsObjectNameEXT")) return (PFN_vkVoidFunction)name_object;
    return down_device?down_device(d,name):NULL;
}

static VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL get_instance(VkInstance i, const char *name)
{
    if (!strcmp(name,"vkGetInstanceProcAddr")) return (PFN_vkVoidFunction)get_instance;
    if (!strcmp(name,"vkGetDeviceProcAddr")) return (PFN_vkVoidFunction)get_device;
    if (!strcmp(name,"vkCreateInstance")) return (PFN_vkVoidFunction)create_instance;
    if (!strcmp(name,"vkCreateDevice")) return (PFN_vkVoidFunction)create_device;
    if (!strcmp(name,"vkCreateImage")) return (PFN_vkVoidFunction)create_image;
    if (!strcmp(name,"vkSetDebugUtilsObjectNameEXT")) return (PFN_vkVoidFunction)name_object;
    return down_instance?down_instance(i,name):NULL;
}

static VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL get_physical(VkInstance i, const char *name)
{
    return down_physical?down_physical(i,name):NULL;
}

__attribute__((visibility("default"))) VKAPI_ATTR VkResult VKAPI_CALL
vkNegotiateLoaderLayerInterfaceVersion(VkNegotiateLayerInterface *version)
{
    if (!version || version->sType!=LAYER_NEGOTIATE_INTERFACE_STRUCT || version->loaderLayerInterfaceVersion<2)
        return VK_ERROR_INITIALIZATION_FAILED;
    version->loaderLayerInterfaceVersion=2;
    version->pfnGetInstanceProcAddr=get_instance;
    version->pfnGetDeviceProcAddr=get_device;
    version->pfnGetPhysicalDeviceProcAddr=get_physical;
    return VK_SUCCESS;
}
