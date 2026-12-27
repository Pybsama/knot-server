#import "Motor.h"

@implementation Motor
- (void)start { [self startWithSpeed:1]; }
- (void)startWithSpeed:(int)speed { self.speed = speed; }
@end
