#import <AppKit/AppKit.h>

// winit owns the NSApplication delegate. Receive Finder's open-documents event
// separately, including the one delivered before the first egui frame.
@interface ReaderOpenDocuments : NSObject
@end

static void (*enqueue)(const char *);

@implementation ReaderOpenDocuments
+ (void)willFinishLaunching:(NSNotification *)notification {
    [[NSAppleEventManager sharedAppleEventManager]
        setEventHandler:self andSelector:@selector(openDocuments:reply:)
        forEventClass:kCoreEventClass andEventID:kAEOpenDocuments];
}

+ (void)openDocuments:(NSAppleEventDescriptor *)event reply:(NSAppleEventDescriptor *)reply {
    NSAppleEventDescriptor *files = [event paramDescriptorForKeyword:keyDirectObject];
    for (NSInteger i = 1; i <= files.numberOfItems; ++i) {
        NSURL *url = [files descriptorAtIndex:i].fileURLValue;
        if (url.isFileURL && url.fileSystemRepresentation) {
            enqueue(url.fileSystemRepresentation);
        }
    }
}
@end

void reader_register_open_documents(void (*callback)(const char *)) {
    enqueue = callback;
    [[NSNotificationCenter defaultCenter] addObserver:ReaderOpenDocuments.class
        selector:@selector(willFinishLaunching:) name:NSApplicationWillFinishLaunchingNotification object:nil];
}
