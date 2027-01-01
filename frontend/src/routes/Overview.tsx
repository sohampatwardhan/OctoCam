import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Skeleton } from "@/components/ui/skeleton"
import { useSettings } from "@/hooks/useSettings"

export default function Overview() {
  const { data: settings, isLoading, isError } = useSettings()

  return (
    <div className="flex flex-col gap-6 p-4 sm:p-6">
      <h1 className="font-heading text-2xl font-semibold tracking-tight">Overview</h1>

      {isError ? (
        <p className="text-sm text-muted-foreground">Device unreachable.</p>
      ) : (
        <Card>
          <CardHeader>
            <CardTitle>This camera</CardTitle>
            <CardDescription>A quick summary before you dig into settings.</CardDescription>
          </CardHeader>
          <CardContent>
            {isLoading ? (
              <div className="flex flex-col gap-3">
                <Skeleton className="h-5 w-full" />
                <Skeleton className="h-5 w-full" />
                <Skeleton className="h-5 w-full" />
              </div>
            ) : (
              <dl className="flex flex-col gap-3 text-sm">
                <div className="flex items-center justify-between gap-4">
                  <dt className="text-muted-foreground">Device name</dt>
                  <dd className="font-medium">{settings?.device_name}</dd>
                </div>
                <div className="flex items-center justify-between gap-4">
                  <dt className="text-muted-foreground">Room</dt>
                  <dd className="font-medium">{settings?.room}</dd>
                </div>
                <div className="flex items-center justify-between gap-4">
                  <dt className="text-muted-foreground">Camera label</dt>
                  <dd className="font-medium">{settings?.camera_label}</dd>
                </div>
              </dl>
            )}
          </CardContent>
        </Card>
      )}
    </div>
  )
}
