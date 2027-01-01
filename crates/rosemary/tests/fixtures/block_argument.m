#import <Foundation/Foundation.h>

@interface Captured : NSObject
@property BOOL flag;
@end

@implementation Captured
- (void)dealloc {
    puts("deallocated");
}
@end

/* Unoptimized ARC retains the argument on entry and releases it on return. */
static BOOL call(BOOL (^block)(void)) {
    return block();
}

int main(void) {
    @autoreleasepool {
        Captured *captured = [Captured new];
        call(^{ return captured.flag; });
    }
    puts("end");
    return 0;
}
