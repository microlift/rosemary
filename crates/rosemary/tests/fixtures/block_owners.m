/* Built without ARC, which would copy each block before it is handed over. */
#import <Foundation/Foundation.h>

void objc_setProperty(id, SEL, ptrdiff_t, id, BOOL, signed char);

static id block;

static void report(const char *owner, id kept) {
    printf("%s %s\n", owner, kept == block ? "same" : "copy");
}

@interface Owner : NSObject {
  @public
    id slot;
}
@end

@implementation Owner
- (void)take:(id)argument {
    report("queued perform", argument);
}
@end

int main(void) {
    @autoreleasepool {
        int captured = 1;
        block = (id)^{ printf("%d\n", captured); };
        Owner *owner = [Owner new];
        ptrdiff_t slot = (char *)&owner->slot - (char *)owner;

        report("array", [[NSArray arrayWithObject:block] objectAtIndex:0]);
        NSMutableDictionary *dictionary = [NSMutableDictionary dictionary];
        [dictionary setObject:block forKey:@"key"];
        report("dictionary value", [dictionary objectForKey:@"key"]);
        [dictionary removeAllObjects];
        [dictionary setObject:@"value" forKey:block];
        report("dictionary key", [[dictionary allKeys] objectAtIndex:0]);

        objc_setProperty(owner, @selector(take:), slot, block, NO, NO);
        report("retain property", owner->slot);
        objc_setProperty(owner, @selector(take:), slot, block, NO, YES);
        report("copy property", owner->slot);

        [owner performSelectorOnMainThread:@selector(take:) withObject:block waitUntilDone:NO];
        [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
    }
    return 0;
}
