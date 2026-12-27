#import "Startable.h"

/// Turns the wheels.
@interface Motor : NSObject <Startable>
@property (nonatomic) int speed;
- (void)startWithSpeed:(int)speed;
@end

@interface Motor (Boost)
- (void)boost;
@end
